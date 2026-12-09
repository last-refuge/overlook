//! Synchronization engine for one account.
//!
//! Order of a cycle: probe → download remote changes (merged without clobbering pending
//! local intent) → replay pending operations in sequence → record the outcome. Provider
//! acceptance is required before anything is called Sent, and uncertain sends are
//! reconciled before any retry. Runs on a background thread; the window reloads from the
//! store afterwards.

use overlook_core::threading::assign_conversations;
use overlook_core::time::now;
use overlook_core::*;
use overlook_provider::{CalendarProvider, MailProvider, ProviderError, SendContext, SendOutcome};
use overlook_store::Store;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Default, Clone)]
pub struct SyncOutcome {
    pub state: Option<SyncState>,
    pub calendar_changes: usize,
    pub draft_conflicts: usize,
    /// The provider asked us to slow down; the caller should wait longer before retrying.
    pub rate_limited: bool,
    pub applied: usize,
    pub downloaded: usize,
    pub sent: Vec<String>,
    pub uncertain: Vec<String>,
    pub failed: Vec<String>,
    pub stopped_offline: bool,
    /// A configured CardDAV or Graph connection was checked during this pass.
    pub checked_connected_contacts: bool,
    /// A verifying sync ran (start-up or the Sync button).
    pub verified: bool,
    /// The check compared the store with the provider's full list. Only providers that can
    /// list everything (IMAP) do; for the others a verifying sync is an ordinary one.
    pub compared: bool,
    /// What the check repaired: stale rows removed, missing messages queued, flags fixed.
    pub repaired: usize,
    /// Downloads are still queued: this sync used its time slice ([`DOWNLOAD_SLICE`]) and
    /// handed back so the user's changes and new mail aren't held up. Sync again soon.
    pub more_to_download: bool,
}

/// What a verifying sync must change so the store matches the provider's full list.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Repair {
    /// Stored, but the provider no longer has them.
    pub stale: Vec<MessageId>,
    /// The provider has them, the store doesn't.
    pub missing: Vec<ProviderId>,
    /// Read/starred as the provider has them, where the store differs.
    pub flags: Vec<(MessageId, bool, bool)>,
}

impl Repair {
    pub fn len(&self) -> usize {
        self.stale.len() + self.missing.len() + self.flags.len()
    }
}

/// Compares the store's rows (`id, provider id, read, starred`) with the provider's full
/// list: `complete` is what it tracks, with flags; `untracked` what it holds beyond that
/// (older mail, search results), which is neither stale nor to be downloaded. Messages with a
/// local change still on its way (`protected`) are left alone, and so are local-only Sent
/// copies, which no server listing contains. `withheld` are provider ids a queued change
/// removed locally before the server did (Empty Folder): they are not downloaded again.
pub(crate) fn plan_repair(
    rows: &[(MessageId, ProviderId, bool, bool)],
    complete: &[overlook_provider::RemoteState],
    untracked: &[ProviderId],
    protected: &std::collections::BTreeSet<MessageId>,
    withheld: &std::collections::HashSet<ProviderId>,
) -> Repair {
    let remote: std::collections::HashMap<&ProviderId, &overlook_provider::RemoteState> = complete.iter().map(|s| (&s.provider_id, s)).collect();
    let held: std::collections::HashSet<&ProviderId> = untracked.iter().collect();
    let local: std::collections::HashSet<&ProviderId> = rows.iter().map(|(_, pid, _, _)| pid).collect();
    let mut repair = Repair::default();
    for (id, pid, read, starred) in rows {
        if protected.contains(id) || overlook_provider::imap::is_local_placeholder(pid) {
            continue;
        }
        match remote.get(pid) {
            None if held.contains(pid) => {}
            None => repair.stale.push(id.clone()),
            Some(s) if s.read != *read || s.starred != *starred => repair.flags.push((id.clone(), s.read, s.starred)),
            Some(_) => {}
        }
    }
    repair.missing = complete.iter().filter(|s| !local.contains(&s.provider_id) && !withheld.contains(&s.provider_id)).map(|s| s.provider_id.clone()).collect();
    repair
}

/// Provider ids that queued permanent deletions carry: their rows are already gone, and the
/// server still has them until the deletion replays.
fn pending_deletions(store: &Store, account: &AccountId) -> std::collections::HashSet<ProviderId> {
    store
        .pending_operations(account)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|op| match op.kind {
            OperationKind::DeleteForever { provider_ids, .. } => Some(provider_ids),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Recorded on a send operation the provider could neither confirm nor rule out.
pub const UNCERTAIN_SEND_WORDING: &str = "The server accepted the message but no copy was found. Send it again or discard it.";

pub const CALENDAR_SIGNIN_WORDING: &str = "Sign in again to connect your calendar. Mail keeps working meanwhile.";

pub fn calendar_status_key(account: &AccountId) -> String {
    format!("cal_status:{}", account.0)
}

pub fn calendar_status(store: &Store, account: &AccountId) -> SyncState {
    store.setting::<SyncState>(&calendar_status_key(account)).ok().flatten().unwrap_or(SyncState::Offline)
}

fn set_calendar_status(store: &Store, account: &AccountId, state: &SyncState) {
    let _ = store.set_setting(&calendar_status_key(account), state);
}

fn calendar_token_key(calendar: &CalendarId) -> String {
    format!("cal_sync:{}", calendar.0)
}

pub fn contacts_synced_key(account: &AccountId) -> String {
    format!("contacts_synced_at:{}", account.0)
}

/// Refreshes the address book once a day, or for an account whose contacts are at a contacts
/// server, sends edits and checks for changes ([`crate::carddav_sync`], or
/// [`crate::graph_contacts_sync`] for Microsoft's). Failures are logged and
/// retried next time; they never affect the mail sync state.
async fn sync_contacts(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome) {
    const DAY: i64 = 24 * 3_600_000;
    if let Some(refused) = sync_connected_contacts(store, account) {
        outcome.checked_connected_contacts = true;
        outcome.failed.extend(refused);
        return;
    }
    let key = contacts_synced_key(&account.id);
    let last = store.setting::<i64>(&key).ok().flatten().unwrap_or(0);
    if now() - last < DAY {
        return;
    }
    match provider.fetch_contacts(account).await {
        Ok(Some(contacts)) => {
            if let Err(e) = store.replace_contacts(&account.id, &contacts) {
                warn!("could not store contacts for {}: {e}", account.email);
                return;
            }
            info!("synced {} contacts for {}", contacts.len(), account.email);
            let _ = store.set_setting(&key, &now());
        }
        Ok(None) => {
            let _ = store.set_setting(&key, &now());
        }
        Err(e) => warn!("contacts sync failed for {}: {e}", account.email),
    }
}

/// CardDAV and Graph connections can be used even if mail isn't connected.
pub(crate) fn sync_connected_contacts(store: &Store, account: &Account) -> Option<Vec<String>> {
    let connection = store.contacts_connection(&account.id).ok().flatten()?;
    Some(match connection.credential {
        ContactsCredential::Microsoft => crate::graph_contacts_sync::run(store, account, &connection),
        _ => crate::carddav_sync::run(store, account, &connection),
    })
}

/// Downloads calendars and events. Errors are recorded in the calendar status only; they
/// never block mail.
async fn sync_calendar(store: &Store, provider: &dyn CalendarProvider, account: &Account, outcome: &mut SyncOutcome) {
    struct CalendarStatusGuard<'a> {
        store: &'a Store,
        acct: &'a AccountId,
        next: SyncState,
    }
    impl Drop for CalendarStatusGuard<'_> {
        fn drop(&mut self) {
            set_calendar_status(self.store, self.acct, &self.next);
        }
    }

    let acct = &account.id;
    let projection = overlook_core::tz::current_definition();
    let zone_revision = overlook_core::tz::revision();
    if !provider.has_calendar_access() {
        set_calendar_status(store, acct, &SyncState::SignInRequired);
        return;
    }
    let fallback = match calendar_status(store, acct) {
        SyncState::Syncing => SyncState::Offline,
        other => other,
    };
    let mut status_guard = CalendarStatusGuard { store, acct, next: fallback };
    set_calendar_status(store, acct, &SyncState::Syncing);
    let calendars = match provider.list_calendars(account).await {
        Ok(c) => c,
        Err(e) => {
            status_guard.next = state_for(&e);
            return;
        }
    };
    if let Err(e) = store.replace_calendars(acct, &calendars) {
        status_guard.next = SyncState::SyncFailed(e.to_string());
        return;
    }
    // Bumped when the event mapping gains fields: existing sync tokens are dropped once so
    // the window is downloaded again with the new fields.
    const CALENDAR_COVERAGE: u32 = 4;
    let coverage_key = format!("cal_coverage:{}", acct.0);
    let refresh = store.setting::<u32>(&coverage_key).ok().flatten().unwrap_or(1) < CALENDAR_COVERAGE;
    let calendars = store.calendars(acct).unwrap_or_default();
    for calendar in calendars.iter().filter(|c| c.visible) {
        let key = calendar_token_key(&calendar.id);
        let token = if refresh { None } else { store.setting::<String>(&key).ok().flatten() };
        let changes = match provider.fetch_events(account, calendar, token.as_deref()).await {
            Ok(c) => c,
            Err(ProviderError::CheckpointExpired) => match provider.fetch_events(account, calendar, None).await {
                Ok(c) => c,
                Err(e) => {
                    status_guard.next = state_for(&e);
                    return;
                }
            },
            Err(e) => {
                status_guard.next = state_for(&e);
                return;
            }
        };
        // Local intent wins until it has been replayed: a locally deleted or edited event
        // that the server still reports must not come back in this download.
        if overlook_core::tz::revision() != zone_revision || overlook_core::tz::current_definition() != projection {
            return;
        }
        match store.apply_calendar_download(acct, &projection, &changes.upserts, &changes.deleted, changes.next_sync_token.as_deref().map(|token| (key.as_str(), token))) {
            Ok(true) => {},
            Ok(false) => return,
            Err(e) => {
                status_guard.next = SyncState::SyncFailed(e.to_string());
                return;
            }
        }
        outcome.calendar_changes += changes.upserts.len() + changes.deleted.len();
    }
    let _ = store.set_setting(&coverage_key, &CALENDAR_COVERAGE);
    status_guard.next = SyncState::UpToDate;
}

pub const RATE_LIMIT_WORDING: &str = "The mail service asked Overlook to slow down. Downloading continues in about a minute.";

/// Messages downloaded in full per batch before progress is committed to the store.
const DOWNLOAD_BATCH: usize = 10;
/// Header-only messages per batch, for providers where headers cost less.
const HEADER_BATCH: usize = 30;
/// Up to this many new messages download in full straight away; more are listed by their
/// headers first, so the newest mail shows within the first batch.
const DIRECT_DOWNLOAD: usize = 25;
/// The most new messages one catch-up downloads, newest first. Older ones stay on the
/// server, where online search finds them.
const CATCH_UP_LIMIT: usize = 1_000;
/// How long one sync downloads before handing back. The rest stays queued for the next sync,
/// which follows at once, so what the user does meanwhile goes out between slices.
pub const DOWNLOAD_SLICE: Duration = Duration::from_secs(20);

/// Bump when the set of views the first download covers changes; accounts downloaded with
/// an older version list the new views and queue what is missing, keeping their checkpoint.
const COVERAGE_VERSION: u32 = 4;

fn coverage_key(account: &AccountId) -> String {
    format!("download_coverage:{}", account.0)
}

/// Adds snapshot ids to the backlog (de-duplicated). With `only_missing`, ids already on
/// disk are skipped; otherwise they are re-downloaded (used when the mapping gained fields),
/// through their own queue, since the backlog skips bodies already here.
fn enqueue(store: &Store, account: &AccountId, ids: Vec<ProviderId>, only_missing: bool) {
    let key = if only_missing { backlog_key(account) } else { redownload_key(account) };
    let mut queued = queue(store, &key);
    let mut seen: std::collections::HashSet<ProviderId> = queued.iter().cloned().collect();
    for pid in ids {
        if seen.contains(&pid) {
            continue;
        }
        let present = only_missing && store.message_id_for_provider_id(account, &pid).ok().flatten().is_some();
        if !present && seen.insert(pid.clone()) {
            queued.push(pid);
        }
    }
    save_queue(store, &key, &queued);
}

/// Queues bodies for messages a provider reported header-only (`RemoteChanges::message_ids`).
/// Unlike [`enqueue`], a row that exists without a cached body is still queued.
fn enqueue_bodies(store: &Store, account: &AccountId, ids: Vec<ProviderId>) {
    let mut backlog = backlog(store, account);
    let mut seen: std::collections::HashSet<ProviderId> = backlog.iter().cloned().collect();
    let candidates: Vec<ProviderId> = ids.into_iter().filter(|pid| seen.insert(pid.clone())).collect();
    let cached = store.cached_body_provider_ids(account, &candidates).unwrap_or_default();
    for pid in candidates {
        if !cached.contains(&pid) {
            backlog.push(pid);
        }
    }
    save_backlog(store, account, &backlog);
}

/// Lines downloaded messages up with what is already stored, for providers whose local
/// ids are minted on first sight and whose conversations are not supplied (IMAP, POP3).
/// Gmail ids and thread ids are deterministic, so every step is a no-op for Gmail.
///
/// 1. A message whose provider id is already stored under another local id adopts that id
///    (a body download completing a header-only row).
/// 2. A new message whose Message-ID belongs to a message vanishing in the same cycle is
///    that message after a move made elsewhere: it keeps the local id and leaves `deleted`.
/// 3. A message without a conversation keeps the conversation its row already has;
///    the rest are threaded by `In-Reply-To` / `References` against the store.
pub(crate) fn reconcile_incoming(store: &Store, account: &AccountId, messages: &mut [Message], deleted: &mut Vec<MessageId>) {
    let vanished: Vec<Message> = if deleted.is_empty() || messages.iter().all(|m| m.rfc_message_id.is_none()) {
        Vec::new()
    } else {
        deleted.iter().filter_map(|id| store.message(id).ok().flatten()).collect()
    };
    for m in messages.iter_mut() {
        let mut existing = store.message(&m.id).ok().flatten();
        if existing.is_none() {
            if let Some(pid) = &m.provider_id {
                if let Ok(Some(local)) = store.message_id_for_provider_id(account, pid) {
                    if local != m.id {
                        rename_message(m, local.clone());
                        existing = store.message(&local).ok().flatten();
                    }
                }
            }
        }
        if existing.is_none() {
            if let Some(rfc) = &m.rfc_message_id {
                if let Some(moved) = vanished.iter().find(|v| v.rfc_message_id.as_deref() == Some(rfc.as_str()) && v.provider_id != m.provider_id) {
                    info!("message {} moved at the provider; keeping local id {}", rfc, moved.id);
                    deleted.retain(|d| d != &moved.id);
                    rename_message(m, moved.id.clone());
                    existing = Some(moved.clone());
                } else if let Some(local) = store.messages_by_rfc_id(account, rfc).ok().into_iter().flatten().find(|l| l.provider_id.as_ref().is_some_and(overlook_provider::imap::is_local_placeholder)) {
                    // A Sent copy kept locally because its APPEND failed: the server copy
                    // that turned up is the same message.
                    info!("server copy of {} found; replacing the local Sent copy {}", rfc, local.id);
                    rename_message(m, local.id.clone());
                    existing = Some(local);
                }
            }
        }
        if m.conversation_id.0.is_empty() {
            if let Some(local) = &existing {
                m.conversation_id = local.conversation_id.clone();
            }
        }
    }
    if messages.iter().any(|m| m.conversation_id.0.is_empty()) {
        assign_conversations(messages, |rfc_id| store.conversation_for_rfc_id(account, rfc_id).ok().flatten());
    }
}

fn rename_message(m: &mut Message, id: MessageId) {
    for (n, a) in m.attachments.iter_mut().enumerate() {
        a.message_id = id.clone();
        a.id = AttachmentId(format!("{}:att-{n}", id.0));
    }
    m.id = id;
}

fn state_for(err: &ProviderError) -> SyncState {
    match err {
        ProviderError::Offline | ProviderError::Uncertain => SyncState::Offline,
        ProviderError::SignInRequired => SyncState::SignInRequired,
        ProviderError::RateLimited(_) => SyncState::Paused(RATE_LIMIT_WORDING.into()),
        ProviderError::Temporary(m) | ProviderError::Rejected(m) => SyncState::SyncFailed(m.clone()),
        ProviderError::CheckpointExpired => SyncState::SyncFailed("sync checkpoint expired".into()),
    }
}

fn backlog_key(account: &AccountId) -> String {
    format!("download_backlog:{}", account.0)
}

/// Messages waiting for their headers (listed before their bodies download).
fn headers_key(account: &AccountId) -> String {
    format!("download_headers:{}", account.0)
}

/// Messages downloaded again on purpose though their bodies are here (a mapping that gained
/// fields, a part parsed differently now). Kept apart from the backlog, which skips bodies
/// already downloaded.
fn redownload_key(account: &AccountId) -> String {
    format!("redownload_backlog:{}", account.0)
}

/// Stored messages whose labels changed without the provider saying to what: their headers
/// (with labels) are fetched again.
fn refresh_key(account: &AccountId) -> String {
    format!("refresh_headers:{}", account.0)
}

fn queue(store: &Store, key: &str) -> Vec<ProviderId> {
    store.setting::<Vec<String>>(key).ok().flatten().unwrap_or_default().into_iter().map(ProviderId).collect()
}

fn save_queue(store: &Store, key: &str, ids: &[ProviderId]) {
    let raw: Vec<&str> = ids.iter().map(|p| p.0.as_str()).collect();
    let _ = store.set_setting(key, &raw);
}

/// Messages whose bodies are queued for download (survives restarts).
pub fn backlog(store: &Store, account: &AccountId) -> Vec<ProviderId> {
    queue(store, &backlog_key(account))
}

fn save_backlog(store: &Store, account: &AccountId, ids: &[ProviderId]) {
    save_queue(store, &backlog_key(account), ids);
}

/// Before the re-download queue existed, deliberate re-downloads waited in the backlog.
/// Once per account, those still there (bodies already stored) move to their own queue, so
/// the backlog's skip of downloaded bodies can't drop an unfinished refresh.
fn split_redownloads(store: &Store, account: &AccountId) {
    let marker = format!("redownload_split:{}", account.0);
    if store.setting::<bool>(&marker).ok().flatten() == Some(true) {
        return;
    }
    let current = backlog(store, account);
    let cached = store.cached_body_provider_ids(account, &current).unwrap_or_default();
    let (again, missing): (Vec<ProviderId>, Vec<ProviderId>) = current.into_iter().partition(|p| cached.contains(p));
    if !again.is_empty() {
        info!("{} queued re-downloads for {} moved to their own queue", again.len(), account.0);
        let mut queued = queue(store, &redownload_key(account));
        let mut seen: std::collections::HashSet<ProviderId> = queued.iter().cloned().collect();
        for pid in again {
            if seen.insert(pid.clone()) {
                queued.push(pid);
            }
        }
        save_queue(store, &redownload_key(account), &queued);
        save_backlog(store, account, &missing);
    }
    let _ = store.set_setting(&marker, &true);
}

/// Puts `ids` at the head of a queue, in their order, ahead of what was already waiting.
fn enqueue_front(store: &Store, key: &str, ids: &[ProviderId]) {
    if ids.is_empty() {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    let merged: Vec<ProviderId> = ids.iter().cloned().chain(queue(store, key)).filter(|p| seen.insert(p.clone())).collect();
    save_queue(store, key, &merged);
}

/// Queues messages to download, ahead of older work. With a provider whose headers cost
/// less (Gmail), more than [`DIRECT_DOWNLOAD`] are listed by their headers first, so the
/// message list fills in quickly, and their bodies follow. `limit` keeps the first that many.
fn queue_downloads(store: &Store, provider: &dyn MailProvider, account: &AccountId, ids: Vec<ProviderId>, limit: Option<usize>) {
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<ProviderId> = ids.into_iter().filter(|p| seen.insert(p.clone())).collect();
    let cached = store.cached_body_provider_ids(account, &unique).unwrap_or_default();
    let mut wanted: Vec<ProviderId> = unique.into_iter().filter(|p| !cached.contains(p)).collect();
    if let Some(limit) = limit {
        if wanted.len() > limit {
            info!("{} new messages for {}; downloading the newest {limit}", wanted.len(), account.0);
            wanted.truncate(limit);
        }
    }
    if provider.has_cheap_headers() && wanted.len() > DIRECT_DOWNLOAD {
        let unlisted: Vec<ProviderId> = wanted
            .iter()
            .filter(|p| store.message_id_for_provider_id(account, p).ok().flatten().is_none())
            .cloned()
            .collect();
        enqueue_front(store, &headers_key(account), &unlisted);
    }
    enqueue_front(store, &backlog_key(account), &wanted);
}

/// Applies label changes the provider reported without content to the stored copies.
/// Returns the stored messages whose change came without its result (their headers are
/// fetched again), and the ones not stored that now belong in the Inbox or Starred.
fn apply_relabels(store: &Store, account: &AccountId, relabeled: &[overlook_provider::Relabel], protected: &std::collections::BTreeSet<MessageId>) -> Result<(Vec<ProviderId>, Vec<ProviderId>), ProviderError> {
    if relabeled.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let wanted: std::collections::BTreeSet<LabelId> = store.labels(account).unwrap_or_default().into_iter().filter(|l| matches!(l.kind, LabelKind::Inbox | LabelKind::Starred)).map(|l| l.id).collect();
    let mut updated = Vec::new();
    let mut refresh = Vec::new();
    let mut fetch = Vec::new();
    for change in relabeled {
        let stored = store.message_id_for_provider_id(account, &change.provider_id).ok().flatten().and_then(|id| store.message(&id).ok().flatten());
        match (stored, &change.state) {
            (Some(mut m), Some(state)) => {
                m.label_ids = state.label_ids.clone();
                m.is_read = state.is_read;
                m.is_starred = state.is_starred;
                m.is_important = state.is_important;
                m.category = state.category.clone();
                m.is_outgoing |= state.is_sent;
                updated.push(m);
            }
            (Some(_), None) => refresh.push(change.provider_id.clone()),
            // Gmail's star is a flag here, not a stored label.
            (None, Some(state)) if state.is_starred || state.label_ids.iter().any(|l| wanted.contains(l)) => fetch.push(change.provider_id.clone()),
            (None, _) => {}
        }
    }
    store.merge_remote_messages(&updated, protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
    Ok((refresh, fetch))
}

/// Downloads queued headers in batches, committing each, until the queue is empty or the
/// slice is used up: label refreshes of stored messages first, then new mail to list.
async fn drain_headers(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome, deadline: Instant) -> Result<(), ProviderError> {
    drain_header_queue(store, provider, account, outcome, deadline, &refresh_key(&account.id), false).await?;
    drain_header_queue(store, provider, account, outcome, deadline, &headers_key(&account.id), true).await
}

/// `skip_stored`: a message stored meanwhile (opened, or downloaded in full) needs no
/// headers. Label refreshes are of stored messages, so they don't skip.
async fn drain_header_queue(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome, deadline: Instant, key: &str, skip_stored: bool) -> Result<(), ProviderError> {
    let acct = &account.id;
    let key = key.to_owned();
    let mut ids = queue(store, &key);
    if ids.is_empty() {
        return Ok(());
    }
    let labels = store.labels(acct).unwrap_or_default();
    while !ids.is_empty() {
        if Instant::now() >= deadline {
            outcome.more_to_download = true;
            return Ok(());
        }
        let mut take = 0;
        let mut batch = Vec::new();
        while batch.len() < HEADER_BATCH && take < ids.len() {
            if !skip_stored || store.message_id_for_provider_id(acct, &ids[take]).ok().flatten().is_none() {
                batch.push(ids[take].clone());
            }
            take += 1;
        }
        if batch.is_empty() {
            ids.drain(..take);
            save_queue(store, &key, &ids);
            continue;
        }
        let protected = store.pending_message_ids(acct).unwrap_or_default();
        let mut messages = match provider.fetch_headers(account, &batch, &labels).await {
            Ok(m) => m,
            Err(e) => {
                save_queue(store, &key, &ids);
                return Err(e);
            }
        };
        reconcile_incoming(store, acct, &mut messages, &mut Vec::new());
        store.merge_remote_messages(&messages, &protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
        outcome.downloaded += messages.len();
        ids.drain(..take);
        save_queue(store, &key, &ids);
    }
    Ok(())
}

/// Messages still to download for an account, for the status bar.
pub fn queued_downloads(store: &Store, account: &AccountId) -> usize {
    // Everything listed by its headers also waits in the backlog for its body.
    backlog(store, account).len() + queue(store, &redownload_key(account)).len()
}

/// Downloads queued message bodies in small batches, committing after each batch so an
/// interruption (quota, offline, crash) keeps what was fetched. Headers waiting to be listed
/// go first, then bodies not downloaded yet, then deliberate re-downloads. Stops when the
/// slice ending at `deadline` is used up.
async fn drain_backlog(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome, deadline: Instant) -> Result<(), ProviderError> {
    drain_headers(store, provider, account, outcome, deadline).await?;
    drain_body_queue(store, provider, account, outcome, deadline, &backlog_key(&account.id), true).await?;
    drain_body_queue(store, provider, account, outcome, deadline, &redownload_key(&account.id), false).await
}

/// `skip_cached`: a body that arrived meanwhile (the message was opened, and downloaded
/// then) is not fetched again. Only this sync writes the queues (one sync per account at a
/// time), so the window never edits them and nothing it does can lose a queued message.
async fn drain_body_queue(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome, deadline: Instant, key: &str, skip_cached: bool) -> Result<(), ProviderError> {
    let acct = &account.id;
    let mut ids = queue(store, key);
    if ids.is_empty() {
        return Ok(());
    }
    let labels = store.labels(acct).unwrap_or_default();
    while !ids.is_empty() {
        if Instant::now() >= deadline {
            outcome.more_to_download = true;
            return Ok(());
        }
        let mut take = 0;
        let mut batch = Vec::new();
        if !skip_cached {
            take = ids.len().min(DOWNLOAD_BATCH);
            batch.extend_from_slice(&ids[..take]);
        } else {
            while batch.len() < DOWNLOAD_BATCH && take < ids.len() {
                let end = (take + DOWNLOAD_BATCH * 4).min(ids.len());
                let cached = store.cached_body_provider_ids(acct, &ids[take..end]).unwrap_or_default();
                while batch.len() < DOWNLOAD_BATCH && take < end {
                    if !cached.contains(&ids[take]) {
                        batch.push(ids[take].clone());
                    }
                    take += 1;
                }
            }
        }
        if batch.is_empty() {
            ids.drain(..take);
            save_queue(store, key, &ids);
            continue;
        }
        let protected = store.pending_message_ids(acct).unwrap_or_default();
        let mut messages = match provider.fetch_messages(account, &batch, &labels).await {
            Ok(m) => m,
            Err(e) => {
                save_queue(store, key, &ids);
                return Err(e);
            }
        };
        reconcile_incoming(store, acct, &mut messages, &mut Vec::new());
        store.merge_remote_messages(&messages, &protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
        outcome.downloaded += messages.len();
        ids.drain(..take);
        save_queue(store, key, &ids);
    }
    Ok(())
}

/// Keeps the store's `imap_folders` (IMAP) or `pop3_seen` (POP3) rows in step with the
/// provider's checkpoint, so that state can be read without parsing the checkpoint. The
/// checkpoint stays authoritative; other providers have no such rows.
fn mirror_provider_state(store: &Store, provider: &dyn MailProvider, account: &AccountId, checkpoint: Option<&str>) {
    let Some(cp) = checkpoint else { return };
    let result = match provider.kind() {
        ProviderKind::Imap => store.replace_imap_folders(account, &overlook_provider::imap::folder_states(cp)),
        ProviderKind::Pop3 => store.replace_pop3_seen(account, &overlook_provider::pop3::seen_rows(cp)),
        _ => return,
    };
    if let Err(e) = result {
        warn!("could not record {} state for {}: {e}", provider.kind().label(), account.0);
    }
}

/// Stores a snapshot's labels. For a local-primary account (POP3) the provider's labels are
/// local too, so they are merged rather than replacing what the user made here.
fn store_snapshot_labels(store: &Store, account: &AccountId, labels: &[Label]) -> Result<(), ProviderError> {
    let local_primary = store.is_local_primary(account).unwrap_or(false);
    if local_primary {
        for label in labels {
            store.upsert_label(label).map_err(|e| ProviderError::Temporary(e.to_string()))?;
        }
        Ok(())
    } else {
        store.replace_labels(account, labels).map_err(|e| ProviderError::Temporary(e.to_string()))
    }
}

/// Downloads remote state. Returns the number of messages written.
/// Messages a queued move still has to send to the provider. Their vanishing from a folder
/// is the move's own doing (or an earlier attempt's, interrupted before the store heard),
/// so the download must not delete them: the replay re-identifies them.
fn pending_moves(store: &Store, account: &AccountId) -> std::collections::BTreeSet<MessageId> {
    store.pending_operations(account).unwrap_or_default().iter().filter(|op| op.kind.is_move()).flat_map(|op| op.kind.message_ids().iter().cloned()).collect()
}

async fn download_full(
    store: &Store,
    provider: &dyn MailProvider,
    account: &Account,
    protected: &std::collections::BTreeSet<MessageId>,
    outcome: &mut SyncOutcome,
    deadline: Instant,
) -> Result<usize, ProviderError> {
    let acct = &account.id;
    let mut snapshot = provider.fetch_snapshot(account).await?;
    store_snapshot_labels(store, acct, &snapshot.labels)?;
    reconcile_incoming(store, acct, &mut snapshot.messages, &mut Vec::new());
    store.merge_remote_messages(&snapshot.messages, protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
    store.set_checkpoint(acct, snapshot.checkpoint.as_deref()).map_err(|e| ProviderError::Temporary(e.to_string()))?;
    mirror_provider_state(store, provider, acct, snapshot.checkpoint.as_deref());
    outcome.downloaded += snapshot.messages.len();
    // Queue what is not on disk yet; the queues survive restarts. With cheap headers
    // (Gmail) the list fills in first; other providers keep their header-only rows as
    // they chose them.
    if provider.has_cheap_headers() {
        queue_downloads(store, provider, acct, snapshot.message_ids, None);
    } else {
        enqueue(store, acct, snapshot.message_ids, true);
    }
    let _ = store.set_setting(&coverage_key(acct), &COVERAGE_VERSION);
    drain_backlog(store, provider, account, outcome, deadline).await?;
    Ok(outcome.downloaded)
}

/// An account downloaded before the current view coverage lists the new views and queues
/// what is missing. The existing checkpoint stays valid, so nothing is skipped.
async fn extend_coverage(
    store: &Store,
    provider: &dyn MailProvider,
    account: &Account,
    protected: &std::collections::BTreeSet<MessageId>,
    outcome: &mut SyncOutcome,
    deadline: Instant,
) -> Result<(), ProviderError> {
    let acct = &account.id;
    let covered = store.setting::<u32>(&coverage_key(acct)).ok().flatten().unwrap_or(1);
    if covered >= COVERAGE_VERSION {
        return Ok(());
    }
    let mut snapshot = provider.fetch_snapshot(account).await?;
    store_snapshot_labels(store, acct, &snapshot.labels)?;
    reconcile_incoming(store, acct, &mut snapshot.messages, &mut Vec::new());
    store.merge_remote_messages(&snapshot.messages, protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
    // Version 3 added category/importance hints to the mapping: refresh what is stored.
    enqueue(store, acct, snapshot.message_ids, covered >= 4);
    let _ = store.set_setting(&coverage_key(acct), &COVERAGE_VERSION);
    info!("extended download coverage for {}", account.email);
    drain_backlog(store, provider, account, outcome, deadline).await
}

/// `deferred` collects messages whose remote deletion was held back for a pending move,
/// with the provider id that vanished; `run_sync` deletes them after the replay when the
/// move could not find them either.
async fn download(store: &Store, provider: &dyn MailProvider, account: &Account, outcome: &mut SyncOutcome, deferred: &mut Vec<(MessageId, ProviderId)>, verify: bool) -> Result<usize, ProviderError> {
    let acct = &account.id;
    let deadline = Instant::now() + DOWNLOAD_SLICE;
    // First, before anything is queued the new way.
    split_redownloads(store, acct);
    let protected = store.pending_message_ids(acct).unwrap_or_default();
    let moving = pending_moves(store, acct);
    let checkpoint = store.checkpoint(acct).ok().flatten();

    match checkpoint {
        Some(cp) => {
            let fetched = if verify {
                provider.verify_changes(account, &cp).await
            } else {
                provider.fetch_changes(account, &cp).await
            };
            match fetched {
                Ok(mut changes) => {
                    if let Some(labels) = &changes.labels {
                        store.replace_labels(acct, labels).map_err(|e| ProviderError::Temporary(e.to_string()))?;
                    }
                    // Label changes reported without content update the stored copies in place.
                    let (refresh, relisted) = apply_relabels(store, acct, &changes.relabeled, &protected)?;
                    // New mail, newest and Inbox first, ahead of older queued work. Queued before
                    // the checkpoint moves past it, so a stop or a crash keeps it, and the next sync
                    // carries on from the queue instead of reading the history again.
                    let mut wanted = std::mem::take(&mut changes.to_download);
                    wanted.extend(relisted);
                    queue_downloads(store, provider, acct, wanted, Some(CATCH_UP_LIMIT));
                    if !refresh.is_empty() {
                        if provider.has_cheap_headers() {
                            enqueue_front(store, &refresh_key(acct), &refresh);
                        } else {
                            enqueue(store, acct, refresh, false);
                        }
                    }
                    // Providers that mint local ids on first sight report deletions by provider id.
                    let mut deleted_set: std::collections::HashSet<MessageId> = changes.deleted.iter().cloned().collect();
                    for pid in std::mem::take(&mut changes.deleted_provider_ids) {
                        if let Ok(Some(id)) = store.message_id_for_provider_id(acct, &pid) {
                            if moving.contains(&id) {
                                deferred.push((id, pid));
                            } else if deleted_set.insert(id.clone()) {
                                changes.deleted.push(id);
                            }
                        }
                    }
                    // A message that vanished from one folder and appeared in another is a move,
                    // not a deletion plus a new message.
                    reconcile_incoming(store, acct, &mut changes.upserts, &mut changes.deleted);
                    store.merge_remote_messages(&changes.upserts, &protected).map_err(|e| ProviderError::Temporary(e.to_string()))?;
                    if !changes.deleted.is_empty() {
                        // Respect remote deletions even if a local change was pending on them.
                        let _ = store.delete_messages(&changes.deleted);
                    }
                    if let Some(new_cp) = changes.checkpoint.as_deref() {
                        store.set_checkpoint(acct, Some(new_cp)).map_err(|e| ProviderError::Temporary(e.to_string()))?;
                        mirror_provider_state(store, provider, acct, Some(new_cp));
                    }
                    outcome.downloaded += changes.upserts.len();
                    if !changes.message_ids.is_empty() {
                        enqueue_bodies(store, acct, std::mem::take(&mut changes.message_ids));
                    }
                    if let Some(complete) = changes.complete.take() {
                        // Pending changes may have been queued meanwhile; read them again.
                        let protected = store.pending_message_ids(acct).unwrap_or_default();
                        let withheld = pending_deletions(store, acct);
                        let rows = store.message_states(acct).unwrap_or_default();
                        let repair = plan_repair(&rows, &complete, &changes.untracked, &protected, &withheld);
                        if repair.len() > 0 {
                            info!("sync check for {}: {} stale, {} missing, {} flags fixed", account.email, repair.stale.len(), repair.missing.len(), repair.flags.len());
                        }
                        if !repair.stale.is_empty() {
                            store.delete_messages(&repair.stale).map_err(|e| ProviderError::Temporary(e.to_string()))?;
                        }
                        if !repair.flags.is_empty() {
                            store.set_remote_flags(acct, &repair.flags).map_err(|e| ProviderError::Temporary(e.to_string()))?;
                        }
                        outcome.repaired += repair.len();
                        outcome.compared = true;
                        enqueue(store, acct, repair.missing, true);
                    }
                    outcome.verified |= verify;
                    drain_backlog(store, provider, account, outcome, deadline).await?;
                    extend_coverage(store, provider, account, &protected, outcome, deadline).await?;
                    // One-time: re-fetch messages whose calendar part was stored before
                    // invitation parsing existed.
                    let invite_key = format!("invites_parsed:{}", acct.0);
                    if store.setting::<bool>(&invite_key).ok().flatten() != Some(true) {
                        let ids = store.messages_needing_invitation_parse(acct).unwrap_or_default();
                        if !ids.is_empty() {
                            enqueue(store, acct, ids, false);
                            drain_backlog(store, provider, account, outcome, deadline).await?;
                        }
                        let _ = store.set_setting(&invite_key, &true);
                    }
                    // One-time: re-fetch messages with cid: images stored before Content-ID was kept.
                    let inline_key = format!("inline_cids_parsed:{}", acct.0);
                    if store.setting::<bool>(&inline_key).ok().flatten() != Some(true) {
                        let ids = store.messages_needing_inline_parse(acct).unwrap_or_default();
                        if !ids.is_empty() {
                            enqueue(store, acct, ids, false);
                            drain_backlog(store, provider, account, outcome, deadline).await?;
                        }
                        let _ = store.set_setting(&inline_key, &true);
                    }
                    Ok(outcome.downloaded)
                }
                Err(ProviderError::CheckpointExpired) => {
                    info!("checkpoint expired for {}; full resynchronization", account.email);
                    download_full(store, provider, account, &protected, outcome, deadline).await
                }
                Err(e) => Err(e),
            }
        }
        _ => download_full(store, provider, account, &protected, outcome, deadline).await,
    }
}

/// Downloads into the cache under the caller's account sync lease. This path
/// skips the operation and draft queues and is used for read-only IMAP refreshes.
pub(crate) async fn refresh_mail_cache(
    store: &Store,
    provider: &dyn MailProvider,
    account: &Account,
) -> Result<usize, ProviderError> {
    provider.probe().await?;
    let mut outcome = SyncOutcome::default();
    let mut deferred = Vec::new();
    AsBackground(download(store, provider, account, &mut outcome, &mut deferred, false)).await
}

/// Sends pending local changes (sends, label changes, calendar and contact edits) to the
/// provider in order, and returns the state to report.
async fn replay_operations(
    store: &Arc<Store>,
    provider: &Arc<dyn MailProvider>,
    calendar: &Option<Arc<dyn CalendarProvider>>,
    account: &Account,
    outcome: &mut SyncOutcome,
) -> SyncState {
    let acct = account.id.clone();
    let labels = store.labels(&acct).unwrap_or_default();
    let sent_label = labels.iter().find(|l| l.kind == LabelKind::Sent).map(|l| l.id.clone());
    let calendars = store.calendars(&acct).unwrap_or_default();
    let ops = match store.pending_operations(&acct) {
        Ok(ops) => ops,
        Err(e) => return SyncState::SyncFailed(e.to_string()),
    };

    // Fewer provider calls: overridden flag changes are skipped and runs of the same change
    // go as one batch. Each sent operation stands for the queued ones in `covered`.
    let plan = overlook_core::ops::plan_replay(
        ops.into_iter()
            .filter(|op| !matches!(op.state, OperationState::Applied | OperationState::Failed))
            .collect(),
    );
    for id in &plan.superseded {
        let _ = store.set_operation_state(id, OperationState::Applied, None);
    }
    let set_states = |covered: &[OperationId], state: OperationState, error: Option<&str>| {
        for id in covered {
            let _ = store.set_operation_state(id, state.clone(), error);
        }
    };
    // A send waits out the undo delay in the Outbox; the window syncs again when it ends.
    let undo_ms = i64::from(store.setting::<overlook_core::prefs::Prefs>("prefs").ok().flatten().map(|p| p.undo_send_secs).unwrap_or(0)) * 1000;
    let mut final_state = SyncState::UpToDate;
    // Contact edits of an account with a CardDAV connection go to that server, earlier in the
    // sync, not to the mail provider.
    let contacts_elsewhere = store.contacts_connection(&acct).ok().flatten().is_some();
    for (op, covered) in plan.send {
        if contacts_elsewhere && op.kind.is_contact() {
            continue;
        }
        if !matches!(op.kind, OperationKind::SendDraft { .. }) {
            set_states(&covered, OperationState::InFlight, None);
        }
        match &op.kind {
            OperationKind::SendDraft { .. } => {
                let (draft, needs_reconcile) = match store.claim_send(&op, undo_ms) {
                    Ok(Some(claim)) => claim,
                    Ok(None) => continue,
                    Err(e) => return SyncState::SyncFailed(e.to_string()),
                };
                let subject = draft.display_subject();
                let finish = |draft_state, error: &str| {
                    store.finish_send_attempt(&op, &draft_state, error).map_err(|e| SyncState::SyncFailed(e.to_string()))
                };
                let outgoing_font = store
                    .setting::<overlook_core::Prefs>("prefs")
                    .ok()
                    .flatten()
                    .and_then(|p| p.fonts.outgoing_font());
                let context = SendContext {
                    sent_label: sent_label.clone(),
                    in_reply_to: draft.in_reply_to.as_ref().and_then(|id| store.message(id).ok().flatten()),
                    labels: labels.clone(),
                    outgoing_font,
                };
                let send_result = if needs_reconcile {
                    match provider.reconcile_send(&account, &draft).await {
                        Ok(SendOutcome::Delivered(provider_id)) => {
                            let rfc = overlook_provider::draft_message_id(&draft);
                            let mut message = overlook_provider::sample::sent_message_with_font(
                                &account,
                                &draft,
                                context.in_reply_to.as_ref(),
                                &provider_id,
                                &rfc,
                                sent_label.as_ref(),
                                now(),
                                context.outgoing_font.as_ref(),
                            );
                            if provider.kind() == ProviderKind::Gmail {
                                message.id = overlook_provider::gmail::mapping::local_message_id(&account.id, &provider_id.0);
                            } else if let Ok(Some(existing_id)) = store.message_id_for_provider_id(&account.id, &provider_id) {
                                message.id = existing_id;
                            }
                            if draft.conversation_id.is_none() {
                                if let Some(existing) = store
                                    .message(&message.id)
                                    .ok()
                                    .flatten()
                                    .filter(|m| !m.conversation_id.0.is_empty())
                                {
                                    message.conversation_id = existing.conversation_id;
                                } else if let Some(source) = &context.in_reply_to {
                                    if !source.conversation_id.0.is_empty() {
                                        message.conversation_id = source.conversation_id.clone();
                                    }
                                }
                            }
                            Ok(overlook_provider::SentReceipt {
                                message,
                                provider_id,
                                rfc_message_id: Some(rfc),
                            })
                        }
                        // Gmail reports a search miss as NotDelivered. Its index can lag an
                        // accepted send, so only definitive evidence makes a retry safe.
                        Ok(SendOutcome::NotDelivered) if provider.kind() != ProviderKind::Gmail => {
                            provider.send(&account, &draft, context).await
                        }
                        Ok(SendOutcome::Unknown | SendOutcome::NotDelivered) => {
                            if let Err(state) = finish(DraftState::Uncertain, UNCERTAIN_SEND_WORDING) {
                                return state;
                            }
                            continue;
                        }
                        Err(err) => {
                            // A failed lookup says nothing about the original submission.
                            if let Err(state) = finish(DraftState::Uncertain, UNCERTAIN_SEND_WORDING) {
                                return state;
                            }
                            if matches!(err, ProviderError::Rejected(_)) {
                                continue;
                            }
                            outcome.stopped_offline = matches!(err, ProviderError::Offline);
                            outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
                            return state_for(&err);
                        }
                    }
                } else {
                    provider.send(&account, &draft, context).await
                };
                match send_result {
                    Ok(receipt) => {
                        if let Err(e) = store.complete_send(&draft.id, &op.id, &receipt.message) {
                            warn!("complete_send failed: {e}");
                            let _ = finish(DraftState::Uncertain, "Provider accepted the message, but local delivery confirmation could not be saved.");
                            outcome.uncertain.push(subject);
                            return SyncState::SyncFailed(e.to_string());
                        }
                        info!("sent {subject}");
                        outcome.sent.push(subject);
                        outcome.applied += 1;
                    }
                    Err(ProviderError::Uncertain) => {
                        if let Err(state) = finish(DraftState::Uncertain, "connection dropped during sending") {
                            return state;
                        }
                        outcome.uncertain.push(subject);
                        final_state = SyncState::Offline;
                        break;
                    }
                    Err(ProviderError::Rejected(reason)) => {
                        if let Err(state) = finish(DraftState::Failed(reason.clone()), &reason) {
                            return state;
                        }
                        outcome.failed.push(subject);
                    }
                    Err(err) => {
                        if let Err(state) = finish(DraftState::Queued, &err.to_string()) {
                            return state;
                        }
                        final_state = state_for(&err);
                        outcome.stopped_offline = matches!(err, ProviderError::Offline);
                        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
                        break;
                    }
                }
            }
            kind if kind.is_calendar() => {
                let Some(cal) = calendar.as_ref().filter(|c| c.has_calendar_access()) else {
                    let _ = store.set_operation_state(&op.id, OperationState::Pending, Some("calendar access needed"));
                    set_calendar_status(&store, &acct, &SyncState::SignInRequired);
                    continue;
                };
                let (event, projection) = match store.calendar_event_for_replay(kind.event_id().expect("calendar operation has an event id"), &overlook_core::tz::current_definition()) {
                    Ok(snapshot) => snapshot,
                    Err(error) => { let _ = store.set_operation_state(&op.id, OperationState::Pending, Some(&error.to_string())); continue; }
                };
                let zone = match projection.resolve() {
                    Ok(zone) => zone,
                    Err(_) => { let _ = store.set_operation_state(&op.id, OperationState::Pending, Some("Invalid calendar time zone.")); continue; }
                };
                let find_calendar = |id: &CalendarId| calendars.iter().find(|c| &c.id == id).cloned();
                let result: Result<(), ProviderError> = match kind {
                    OperationKind::RespondToEvent { response, .. } => match event.as_ref().and_then(|e| find_calendar(&e.calendar_id).map(|c| (e, c))) {
                        Some((e, c)) => cal.respond(&account, &c, e, *response).await,
                        None => Ok(()),
                    },
                    OperationKind::CreateEvent { .. } => match event.as_ref().and_then(|e| find_calendar(&e.calendar_id).map(|c| (e, c))) {
                        Some((e, c)) => cal.create_event_in_zone(account, &c, e, &zone).await.and_then(|created| store.finish_calendar_write(&created, &projection).map_err(|e| ProviderError::Temporary(e.to_string()))),
                        None => Ok(()),
                    },
                    OperationKind::UpdateEvent { scope, .. } => match event.as_ref().and_then(|e| find_calendar(&e.calendar_id).map(|c| (e, c))) {
                        Some((e, c)) => cal.update_event_scoped_in_zone(account, &c, e, *scope, &zone).await.and_then(|updated| store.finish_calendar_write(&updated, &projection).map_err(|e| ProviderError::Temporary(e.to_string()))),
                        None => Ok(()),
                    },
                    OperationKind::DeleteEvent { calendar_id, provider_id, scope, recurring_event_id, original_start, .. } => match (find_calendar(calendar_id), provider_id) {
                        (Some(c), Some(pid)) => cal.delete_event_scoped(&account, &c, pid, *scope, recurring_event_id.as_deref(), *original_start).await,
                        _ => Ok(()),
                    },
                    _ => Ok(()),
                };
                match result {
                    Ok(()) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Applied, None);
                        outcome.applied += 1;
                    }
                    Err(ProviderError::Rejected(reason)) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Failed, Some(&reason));
                        outcome.failed.push(kind.describe());
                    }
                    Err(err) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Pending, Some(&err.to_string()));
                        final_state = state_for(&err);
                        outcome.stopped_offline = matches!(err, ProviderError::Offline);
                        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
                        break;
                    }
                }
            }
            kind if kind.is_contact() => {
                let contact = kind.contact_id().and_then(|id| store.contact_by_id(&acct, id).ok().flatten());
                let result: Result<(), ProviderError> = match kind {
                    OperationKind::CreateContact { contact_id, target_book: None } => match &contact {
                        Some(c) => provider.create_contact(&account, c).await.and_then(|created| store.mark_contact_synced(&acct, contact_id, &created).map_err(|e| ProviderError::Temporary(e.to_string()))),
                        None => Ok(()),
                    },
                    OperationKind::CreateContact { .. } => Err(ProviderError::Rejected("The selected CardDAV address book is no longer connected.".into())),
                    OperationKind::UpdateContact { contact_id } => match &contact {
                        Some(c) => provider.update_contact(&account, c).await.and_then(|updated| store.mark_contact_synced(&acct, contact_id, &updated).map_err(|e| ProviderError::Temporary(e.to_string()))),
                        None => Ok(()),
                    },
                    OperationKind::DeleteContact { resource_name, .. } => match resource_name {
                        Some(r) => provider.delete_contact(&account, r).await,
                        None => Ok(()),
                    },
                    _ => Ok(()),
                };
                match result {
                    Ok(()) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Applied, None);
                        outcome.applied += 1;
                    }
                    Err(ProviderError::Rejected(reason)) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Failed, Some(&reason));
                        outcome.failed.push(kind.describe());
                    }
                    Err(ProviderError::SignInRequired) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Pending, Some("sign in again to change contacts"));
                    }
                    Err(err) => {
                        let _ = store.set_operation_state(&op.id, OperationState::Pending, Some(&err.to_string()));
                        final_state = state_for(&err);
                        outcome.stopped_offline = matches!(err, ProviderError::Offline);
                        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
                        break;
                    }
                }
            }
            kind => {
                let messages: Vec<Message> = kind.message_ids().iter().filter_map(|id| store.message(id).ok().flatten()).collect();
                match provider.apply(&account, &op, &messages, &labels).await {
                    Ok(applied) => {
                        for label in &applied.labels {
                            if let Err(e) = store.upsert_label(label) {
                                warn!("could not record label {}: {e}", label.name);
                            }
                        }
                        if let Err(e) = store.apply_provider_id_changes(&applied.provider_ids) {
                            warn!("could not record provider id changes: {e}");
                        }
                        set_states(&covered, OperationState::Applied, None);
                        outcome.applied += covered.len();
                    }
                    Err(ProviderError::Rejected(reason)) => {
                        set_states(&covered, OperationState::Failed, Some(&reason));
                        outcome.failed.push(kind.describe());
                        continue;
                    }
                    Err(err) => {
                        set_states(&covered, OperationState::Pending, Some(&err.to_string()));
                        final_state = state_for(&err);
                        outcome.stopped_offline = matches!(err, ProviderError::Offline);
                        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
                        break;
                    }
                }
            }
        }
    }
    final_state
}

/// One sync of an account. `verify` checks everything against the provider and repairs
/// drift (see [`MailProvider::verify_changes`]); otherwise only changes are fetched.
pub async fn run_sync(store: Arc<Store>, provider: Arc<dyn MailProvider>, calendar: Option<Arc<dyn CalendarProvider>>, account: Account, verify: bool) -> SyncOutcome {
    let Some(_lease) = store.try_mail_sync(&account.id) else {
        return SyncOutcome::default();
    };
    let mut outcome = SyncOutcome::default();
    let acct = account.id.clone();

    if let Err(err) = provider.probe().await {
        let state = state_for(&err);
        let _ = store.set_sync_state(&acct, &state, None);
        outcome.state = Some(state);
        outcome.stopped_offline = matches!(err, ProviderError::Offline);
        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
        return outcome;
    }
    let _ = store.set_sync_state(&acct, &SyncState::Syncing, None);

    // Reconcile drafts before replaying sends so any persisted, uncertain draft upload
    // has a known remote identity before the Outbox can remove its local row.
    let draft_error = match crate::draft_sync::synchronize(&store, provider.as_ref(), &account, &crate::data_dir().join("outgoing")).await {
        Ok(conflicts) => { outcome.draft_conflicts += conflicts; None }
        Err(err @ ProviderError::Rejected(_)) => {
            outcome.failed.push(format!("Drafts: {err}"));
            Some(state_for(&err))
        }
        Err(err) => {
            let state = state_for(&err);
            store.set_sync_state(&acct, &state, None).ok();
            outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
            outcome.stopped_offline = matches!(err, ProviderError::Offline);
            outcome.state = Some(state);
            return outcome;
        }
    };

    // What the user already did goes to the server first, so an archive or a send does not
    // wait behind a download. Anything queued meanwhile goes in the pass after it.
    let pre_state = if store.pending_count(&acct).unwrap_or(0) > 0 {
        replay_operations(&store, &provider, &calendar, &account, &mut outcome).await
    } else {
        SyncState::UpToDate
    };
    if outcome.stopped_offline || outcome.rate_limited {
        let _ = store.set_sync_state(&acct, &pre_state, None);
        outcome.state = Some(pre_state);
        return outcome;
    }

    let mut deferred: Vec<(MessageId, ProviderId)> = Vec::new();
    // Downloading is background work: a metered provider (Gmail) leaves part of its quota
    // for what the user opens or sends meanwhile.
    let downloaded = AsBackground(download(&store, provider.as_ref(), &account, &mut outcome, &mut deferred, verify)).await;
    if let Err(err) = downloaded {
        warn!("download paused for {}: {err}", account.email);
        outcome.rate_limited = matches!(err, ProviderError::RateLimited(_));
        let state = state_for(&err);
        let _ = store.set_sync_state(&acct, &state, None);
        outcome.state = Some(state);
        outcome.stopped_offline = matches!(err, ProviderError::Offline);
        return outcome;
    }

    if let Some(cal) = &calendar {
        sync_calendar(&store, cal.as_ref(), &account, &mut outcome).await;
    }
    sync_contacts(&store, provider.as_ref(), &account, &mut outcome).await;

    let mut final_state = if pre_state == SyncState::UpToDate {
        replay_operations(&store, &provider, &calendar, &account, &mut outcome).await
    } else {
        pre_state
    };

    // Held-back deletions: a move that found its message gave it a new provider id; one
    // that did not means the message really is gone.
    let gone: Vec<MessageId> = deferred.into_iter().filter(|(id, pid)| store.message(id).ok().flatten().is_some_and(|m| m.provider_id.as_ref() == Some(pid))).map(|(id, _)| id).collect();
    if !gone.is_empty() {
        info!("{} messages with a pending move are gone from the server", gone.len());
        let _ = store.delete_messages(&gone);
    }

    if let Err(err) = crate::draft_sync::flush_deletions(&store, provider.as_ref(), &account).await {
        outcome.rate_limited |= matches!(err, ProviderError::RateLimited(_));
        outcome.stopped_offline |= matches!(err, ProviderError::Offline);
        final_state = state_for(&err);
    }
    if final_state == SyncState::UpToDate {
        if let Some(state) = draft_error { final_state = state; }
    }
    let success_at = if final_state == SyncState::UpToDate { Some(now()) } else { None };
    let _ = store.set_sync_state(&acct, &final_state, success_at);
    let _ = store.prune_applied(now() - 7 * 86_400_000);
    outcome.state = Some(final_state);
    outcome
}

/// Runs `F` while marking each poll on the current thread as background work so metered
/// providers keep quota headroom for foreground actions.
struct AsBackground<F>(F);

impl<F: std::future::Future> std::future::Future for AsBackground<F> {
    type Output = F::Output;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
        // SAFETY: structural projection to the pinned inner future.
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        overlook_provider::as_background(|| inner.poll(cx))
    }
}

/// Blocks the current thread on a future using a condvar waker (never spin-yielding).
/// The isolated MCP sample process replays through the normal operation
/// engine using only the fictional provider.
pub(crate) async fn replay_sample_changes(
    store: &Arc<Store>,
    sample: &overlook_provider::sample::SampleProvider,
    account: &Account,
) {
    let Some(_lease) = store.try_mail_sync(&account.id) else { return };
    let sample = Arc::new(sample.clone());
    let provider: Arc<dyn MailProvider> = sample.clone();
    let calendar: Option<Arc<dyn CalendarProvider>> = Some(sample);
    let mut outcome = SyncOutcome::default();
    let _ = replay_operations(store, &provider, &calendar, account, &mut outcome).await;
}

pub(crate) fn pollster_block<F: std::future::Future>(f: F) -> F::Output {
    use std::sync::{Condvar, Mutex};
    use std::task::{Context, Poll, Wake, Waker};

    struct Signal {
        notified: Mutex<bool>,
        cvar: Condvar,
    }

    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let mut notified = self.notified.lock().unwrap_or_else(|e| e.into_inner());
            *notified = true;
            self.cvar.notify_one();
        }
    }

    let signal = Arc::new(Signal {
        notified: Mutex::new(false),
        cvar: Condvar::new(),
    });
    let waker = Waker::from(signal.clone());
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        {
            let mut notified = signal.notified.lock().unwrap_or_else(|e| e.into_inner());
            *notified = false;
        }
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => {
                let mut notified = signal.notified.lock().unwrap_or_else(|e| e.into_inner());
                while !*notified {
                    notified = signal.cvar.wait(notified).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use overlook_provider::sample::{sample_mailbox, SampleProvider};
    use std::time::Duration;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        pollster_block(f)
    }

    fn seeded() -> (Arc<Store>, Account, SampleProvider) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = Account {
            id: AccountId::from("sample"),
            provider: ProviderKind::Sample,
            display_name: "Jason Alexander".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };
        store.upsert_account(&account).unwrap();
        let snap = sample_mailbox(&account, now());
        for l in &snap.labels {
            store.upsert_label(l).unwrap();
        }
        store.upsert_messages(&snap.messages).unwrap();
        store.set_checkpoint(&account.id, snap.checkpoint.as_deref()).unwrap();
        (store, account, SampleProvider::new().with_latency(Duration::ZERO))
    }

    fn queued_draft(store: &Store, account: &Account) -> Draft {
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, now());
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Agenda".into();
        draft.body_text = "A few things to cover.".into();
        store.save_draft(&draft).unwrap();
        store.queue_send(&draft).unwrap();
        draft
    }

    fn arc(p: &SampleProvider) -> Arc<dyn MailProvider> {
        Arc::new(p.clone())
    }

    #[test]
    fn a_reopened_window_waits_for_the_previous_accounts_sync() {
        let (store, account, provider) = seeded();
        provider.set_online(true);
        let draft = queued_draft(&store, &account);
        let previous_sync = store.try_mail_sync(&account.id).unwrap();

        let skipped = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert!(skipped.state.is_none());
        assert!(skipped.sent.is_empty());
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Queued);

        drop(previous_sync);
        let resumed = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert_eq!(resumed.sent, vec!["Agenda"]);
        assert_eq!(store.pending_count(&account.id).unwrap(), 0);
    }

    #[test]
    fn offline_sync_leaves_everything_queued() {
        let (store, account, provider) = seeded();
        let first = store.messages_for_account(&account.id).unwrap()[0].id.clone();
        store.apply_change(&account.id, overlook_store::LocalChange::SetStarred { message_ids: vec![first], starred: true }).unwrap();
        queued_draft(&store, &account);
        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert!(outcome.stopped_offline);
        assert_eq!(store.pending_count(&account.id).unwrap(), 2);
        assert_eq!(store.account_status(&account.id).unwrap().state, SyncState::Offline);
        assert_eq!(store.drafts(&account.id, true).unwrap()[0].state, DraftState::Queued);
    }

    #[test]
    fn first_sync_downloads_snapshot_when_store_is_empty() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = Account {
            id: AccountId::from("sample"),
            provider: ProviderKind::Sample,
            display_name: "Jason".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };
        store.upsert_account(&account).unwrap();
        let provider = SampleProvider::new().with_latency(Duration::ZERO);
        provider.set_online(true);
        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert!(outcome.downloaded > 0);
        assert!(store.message_count(&account.id).unwrap() > 0);
        assert_eq!(store.checkpoint(&account.id).unwrap().as_deref(), Some("sample-1"));
        assert_eq!(store.account_status(&account.id).unwrap().state, SyncState::UpToDate);
    }

    #[test]
    fn replay_is_ordered_and_send_needs_provider_acceptance() {
        let (store, account, provider) = seeded();
        let first = store.messages_for_account(&account.id).unwrap()[0].id.clone();
        store.apply_change(&account.id, overlook_store::LocalChange::SetStarred { message_ids: vec![first.clone()], starred: true }).unwrap();
        let draft = queued_draft(&store, &account);
        store.apply_change(&account.id, overlook_store::LocalChange::Archive { message_ids: vec![first] }).unwrap();
        provider.set_online(true);
        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert_eq!(outcome.applied, 3);
        assert_eq!(outcome.sent, vec!["Agenda".to_owned()]);
        assert_eq!(store.pending_count(&account.id).unwrap(), 0);
        assert!(store.draft(&draft.id).unwrap().is_none(), "draft row removed after acceptance");
        let sent = store.conversations(&account.id, &account.email, &overlook_store::MailboxView::Kind(LabelKind::Sent), overlook_store::ListFilter::All, None).unwrap();
        assert!(sent.iter().any(|c| c.subject == "Agenda"));
        assert_eq!(store.account_status(&account.id).unwrap().state, SyncState::UpToDate);
        assert_eq!(provider.applied_operations().len(), 2, "two idempotent operations reached the provider in order");
    }

    #[test]
    fn dropped_connection_during_send_is_uncertain_then_reconciled_without_duplicates() {
        let (store, account, provider) = seeded();
        let draft = queued_draft(&store, &account);
        provider.set_online(true);
        provider.drop_next_send();
        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert_eq!(outcome.uncertain, vec!["Agenda".to_owned()]);
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        assert_eq!(store.pending_operations(&account.id).unwrap()[0].state, OperationState::Uncertain);

        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert_eq!(outcome.sent, vec!["Agenda".to_owned()]);
        assert!(store.draft(&draft.id).unwrap().is_none());
        let sent: Vec<_> = store
            .messages_for_account(&account.id)
            .unwrap()
            .into_iter()
            .filter(|m| m.is_outgoing && m.subject == "Agenda")
            .collect();
        assert_eq!(sent.len(), 1, "exactly one Sent copy");
        assert_eq!(store.account_status(&account.id).unwrap().state, SyncState::UpToDate);
    }

    #[test]
    fn cancelled_send_is_not_sent() {
        let (store, account, provider) = seeded();
        let draft = queued_draft(&store, &account);
        store.cancel_send(&account.id, &draft.id).unwrap();
        provider.set_online(true);
        let outcome = block_on(run_sync(store.clone(), arc(&provider), None, account.clone(), false));
        assert!(outcome.sent.is_empty());
        assert_eq!(store.drafts(&account.id, false).unwrap().len(), 1);
    }

    // ---------------------------------------------------------------- scripted provider

    use overlook_provider::{AppliedChanges, BoxFuture, MailboxSnapshot, RemoteChanges, SentReceipt};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Mutex;

    /// A provider shaped like IMAP: local ids minted on first sight, no thread ids, header-only
    /// changes with bodies downloaded later, and provider ids that change on move.
    #[derive(Default)]
    struct Scripted {
        snapshot: Mutex<MailboxSnapshot>,
        changes: Mutex<Option<RemoteChanges>>,
        bodies: Mutex<HashMap<String, Message>>,
        applied: Mutex<AppliedChanges>,
        fetched: Mutex<Vec<String>>,
    }

    impl MailProvider for Scripted {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Imap
        }
        fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_snapshot(&self, _account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
            let snap = self.snapshot.lock().unwrap().clone();
            Box::pin(async move { Ok(snap) })
        }
        fn fetch_changes(&self, _account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
            let changes = self.changes.lock().unwrap().take().unwrap_or_else(|| RemoteChanges { checkpoint: Some(checkpoint.to_owned()), ..Default::default() });
            Box::pin(async move { Ok(changes) })
        }
        fn fetch_messages(&self, _account: &Account, ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
            let bodies = self.bodies.lock().unwrap();
            self.fetched.lock().unwrap().extend(ids.iter().map(|p| p.0.clone()));
            let found: Vec<Message> = ids.iter().filter_map(|p| bodies.get(&p.0).cloned()).collect();
            Box::pin(async move { Ok(found) })
        }
        fn apply(&self, _account: &Account, _op: &PendingOperation, _messages: &[Message], _labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
            let applied = std::mem::take(&mut *self.applied.lock().unwrap());
            Box::pin(async move { Ok(applied) })
        }
        fn send(&self, _account: &Account, _draft: &Draft, _context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
            Box::pin(async { Err(ProviderError::Rejected("not in this test".into())) })
        }
        fn reconcile_send(&self, _account: &Account, _draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
            Box::pin(async { Ok(SendOutcome::NotDelivered) })
        }
    }

    fn imap_account() -> Account {
        Account { id: AccountId::from("imap:j"), provider: ProviderKind::Imap, display_name: "Jason".into(), email: "jason@example.com".into(), created_at: 0 }
    }

    fn folder(kind: LabelKind, path: &str) -> Label {
        Label { id: LabelId(format!("imap:j:{path}")), account_id: AccountId::from("imap:j"), kind, name: path.into(), provider_id: Some(ProviderId(path.into())), color: None, sort_order: 0 }
    }

    fn raw_message(uid: &str, folder: &str, rfc: &str, in_reply_to: Option<&str>, references: &[&str], date: i64, cached: bool) -> Message {
        Message {
            id: MessageId(format!("imap:j:{}", MessageId::generate())),
            account_id: AccountId::from("imap:j"),
            conversation_id: ConversationId(String::new()),
            provider_id: Some(ProviderId(format!("{folder}\u{1f}1\u{1f}{uid}"))),
            from: Address::named("Maya Chen", "maya@northstar.example"),
            to: vec![Address::named("Jason", "jason@example.com")],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: format!("Message {uid}"),
            snippet: String::new(),
            body: if cached { Body { text: Some(format!("body {uid}")), html: None } } else { Body::default() },
            date,
            is_read: false,
            is_starred: false,
            is_outgoing: false,
            label_ids: [LabelId(format!("imap:j:{folder}"))].into_iter().collect(),
            attachments: vec![],
            rfc_message_id: Some(rfc.into()),
            in_reply_to: in_reply_to.map(str::to_owned),
            references: references.iter().map(|r| r.to_string()).collect(),
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        }
    }

    fn imap_seeded() -> (Arc<Store>, Account, Arc<Scripted>) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = imap_account();
        store.upsert_account(&account).unwrap();
        let provider = Arc::new(Scripted::default());
        *provider.snapshot.lock().unwrap() = MailboxSnapshot {
            labels: vec![folder(LabelKind::Inbox, "INBOX"), folder(LabelKind::Archive, "Archive")],
            messages: vec![
                raw_message("1", "INBOX", "<a@x>", None, &[], 1_000, true),
                raw_message("2", "INBOX", "<b@x>", Some("<a@x>"), &["<a@x>"], 2_000, true),
                raw_message("3", "INBOX", "<z@x>", None, &["<p@x>"], 3_000, true),
            ],
            message_ids: vec![],
            checkpoint: Some("cursor-1".into()),
        };
        (store, account, provider)
    }

    fn by_rfc(store: &Store, rfc: &str) -> Message {
        store.message_by_rfc_id(&AccountId::from("imap:j"), rfc).unwrap().unwrap_or_else(|| panic!("no message {rfc}"))
    }

    #[test]
    fn a_sync_check_repairs_stale_rows_flags_and_missing_mail() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        let pid = |uid: &str| ProviderId(format!("INBOX\u{1f}1\u{1f}{uid}"));
        let state = |uid: &str, read: bool| overlook_provider::RemoteState { provider_id: pid(uid), read, starred: false };
        // The server: 1 was read elsewhere, 2 is gone, 3 unchanged, 9 never reached the store.
        *provider.changes.lock().unwrap() = Some(RemoteChanges { complete: Some(vec![state("1", true), state("3", false), state("9", false)]), checkpoint: Some("cursor-2".into()), ..Default::default() });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), true));
        assert!(outcome.verified && outcome.compared);
        assert_eq!(outcome.repaired, 3, "one stale row, one flag, one missing message");
        assert!(by_rfc(&store, "<a@x>").is_read);
        assert!(store.message_id_for_provider_id(&account.id, &pid("2")).unwrap().is_none());
        assert!(!by_rfc(&store, "<z@x>").is_read);

        // Without a check nothing is compared, even when the provider reports a full list.
        *provider.changes.lock().unwrap() = Some(RemoteChanges { checkpoint: Some("cursor-3".into()), ..Default::default() });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert!(!outcome.verified && outcome.repaired == 0);
    }

    #[test]
    fn a_repair_keeps_mail_outside_the_tracked_window_and_skips_queued_deletions() {
        let id = |s: &str| MessageId::from(s);
        let pid = |s: &str| ProviderId(format!("INBOX\u{1f}1\u{1f}{s}"));
        let state = |uid: &str| overlook_provider::RemoteState { provider_id: pid(uid), read: false, starred: false };
        // "old" came from an online search: the server holds it outside the tracked window.
        let rows = vec![(id("a"), pid("1"), false, false), (id("old"), pid("50"), false, false)];
        let complete = vec![state("1"), state("7"), state("8")];
        // 8 was emptied from the folder here; the deletion has not reached the server yet.
        let withheld: std::collections::HashSet<ProviderId> = [pid("8")].into_iter().collect();
        let repair = plan_repair(&rows, &complete, &[pid("50"), pid("60")], &Default::default(), &withheld);
        assert_eq!(repair, Repair { stale: vec![], missing: vec![pid("7")], flags: vec![] }, "60 is not downloaded, 8 not brought back");
    }

    #[test]
    fn a_repair_leaves_pending_changes_and_local_sent_copies_alone() {
        let id = |s: &str| MessageId::from(s);
        let pid = |s: &str| ProviderId(s.into());
        let rows = vec![
            (id("a"), pid("INBOX\u{1f}1\u{1f}1"), false, false),
            (id("b"), pid("INBOX\u{1f}1\u{1f}2"), false, false),
            (id("c"), pid("local\u{1f}<sent@x>"), true, false),
            (id("d"), pid("INBOX\u{1f}1\u{1f}4"), true, false),
        ];
        let complete = vec![overlook_provider::RemoteState { provider_id: pid("INBOX\u{1f}1\u{1f}1"), read: true, starred: true }];
        // "a" has a local change on its way, so its flags are not overwritten; "b" and "d" are gone.
        let protected: std::collections::BTreeSet<MessageId> = [id("a"), id("d")].into_iter().collect();
        let repair = plan_repair(&rows, &complete, &[], &protected, &Default::default());
        assert_eq!(repair, Repair { stale: vec![id("b")], missing: vec![], flags: vec![] });
        let repair = plan_repair(&rows, &complete, &[], &Default::default(), &Default::default());
        assert_eq!(repair.flags, vec![(id("a"), true, true)]);
        assert_eq!(repair.stale, vec![id("b"), id("d")], "the local Sent copy is never stale");
    }

    #[test]
    fn threads_messages_for_providers_without_thread_ids() {
        let (store, account, provider) = imap_seeded();
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        let (a, b, z) = (by_rfc(&store, "<a@x>"), by_rfc(&store, "<b@x>"), by_rfc(&store, "<z@x>"));
        assert_eq!(a.conversation_id.as_str(), "imap:j:<a@x>");
        assert_eq!(b.conversation_id, a.conversation_id, "the reply joined its parent");
        assert_ne!(z.conversation_id, a.conversation_id);
        assert!(store.messages_for_account(&account.id).unwrap().iter().all(|m| !m.conversation_id.0.is_empty()));

        // Next cycle: a reply to b arrives, and the parent z referenced shows up late.
        *provider.changes.lock().unwrap() = Some(RemoteChanges {
            upserts: vec![raw_message("4", "INBOX", "<c@x>", Some("<b@x>"), &["<a@x>", "<b@x>"], 4_000, true), raw_message("5", "INBOX", "<p@x>", None, &[], 500, true)],
            checkpoint: Some("cursor-2".into()),
            ..Default::default()
        });
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(by_rfc(&store, "<c@x>").conversation_id, a.conversation_id);
        assert_eq!(by_rfc(&store, "<p@x>").conversation_id, z.conversation_id, "a parent downloaded after its reply joins the reply's conversation");
        assert_eq!(store.messages_in_conversation(&account.id, &a.conversation_id).unwrap().len(), 3);
    }

    #[test]
    fn move_seen_elsewhere_keeps_the_local_message() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        let before = by_rfc(&store, "<b@x>");
        assert!(!before.is_starred);

        // Another client starred and archived it: the UID vanished from INBOX and a new one
        // appeared in Archive. (With a local operation still pending on the message, the
        // store would keep the local flags and labels until it replays; that rule is tested
        // in the store crate and is unchanged here.)
        let mut reappeared = raw_message("9", "Archive", "<b@x>", Some("<a@x>"), &["<a@x>"], 2_000, false);
        reappeared.is_starred = true;
        *provider.changes.lock().unwrap() = Some(RemoteChanges { upserts: vec![reappeared], deleted: vec![before.id.clone()], checkpoint: Some("cursor-2".into()), ..Default::default() });
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));

        let all = store.messages_by_rfc_id(&account.id, "<b@x>").unwrap();
        assert_eq!(all.len(), 1, "no duplicate after the move");
        let after = &all[0];
        assert_eq!(after.id, before.id, "the local id survives the move");
        assert_eq!(after.provider_id.as_ref().unwrap().as_str(), "Archive\u{1f}1\u{1f}9");
        assert_eq!(after.label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["imap:j:Archive"]);
        assert_eq!(after.conversation_id, before.conversation_id);
        assert!(after.is_starred, "flags come from the server copy");
        assert_eq!(after.body.text.as_deref(), Some("body 2"), "a header-only reappearance keeps the cached body");
        assert_eq!(store.message_count(&account.id).unwrap(), 3);
    }

    #[test]
    fn header_only_changes_queue_bodies_that_complete_the_same_row() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        let header = raw_message("7", "INBOX", "<h@x>", None, &[], 7_000, false);
        let mut full = raw_message("7", "INBOX", "<h@x>", None, &[], 7_000, true);
        full.id = MessageId::from("imap:j:some-other-uuid");
        provider.bodies.lock().unwrap().insert("INBOX\u{1f}1\u{1f}7".into(), full);
        *provider.changes.lock().unwrap() = Some(RemoteChanges { upserts: vec![header.clone()], message_ids: vec![ProviderId("INBOX\u{1f}1\u{1f}7".into())], checkpoint: Some("cursor-2".into()), ..Default::default() });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert_eq!(provider.fetched.lock().unwrap().as_slice(), ["INBOX\u{1f}1\u{1f}7"]);
        let rows = store.messages_by_rfc_id(&account.id, "<h@x>").unwrap();
        assert_eq!(rows.len(), 1, "the body download updated the header row instead of adding one");
        assert_eq!(rows[0].id, header.id);
        assert_eq!(rows[0].body.text.as_deref(), Some("body 7"));
        assert!(!rows[0].conversation_id.0.is_empty());
        assert!(backlog(&store, &account.id).is_empty());
    }

    #[test]
    fn enqueue_and_enqueue_bodies_deduplicate_preserving_order() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        let pid = |n: usize| ProviderId(format!("INBOX\u{1f}1\u{1f}{n}"));

        // Pre-store one header-only message and one cached-body message.
        let header_only = raw_message("10", "INBOX", "<h10@x>", None, &[], 100, false);
        let cached = raw_message("11", "INBOX", "<c11@x>", None, &[], 100, true);
        store.upsert_messages(&[header_only, cached]).unwrap();

        enqueue(&store, &account.id, vec![pid(20), pid(21), pid(20), pid(10), pid(22), pid(21)], true);
        assert_eq!(backlog(&store, &account.id), vec![pid(20), pid(21), pid(22)]);

        // enqueue_bodies queues header-only (10), skips cached (11), and deduplicates against existing backlog (20).
        enqueue_bodies(&store, &account.id, vec![pid(20), pid(10), pid(11), pid(10), pid(23), pid(23)]);
        assert_eq!(backlog(&store, &account.id), vec![pid(20), pid(21), pid(22), pid(10), pid(23)]);
    }

    #[test]
    fn probe_errors_only_set_stopped_offline_for_offline_error() {
        struct ProbeErrorProvider(ProviderError);
        impl MailProvider for ProbeErrorProvider {
            fn kind(&self) -> ProviderKind { ProviderKind::Imap }
            fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
                let err = self.0.clone();
                Box::pin(async move { Err(err) })
            }
            fn fetch_snapshot(&self, _: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> { unreachable!() }
            fn fetch_changes(&self, _: &Account, _: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> { unreachable!() }
            fn apply(&self, _: &Account, _: &PendingOperation, _: &[Message], _: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> { unreachable!() }
            fn send(&self, _: &Account, _: &Draft, _: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> { unreachable!() }
            fn reconcile_send(&self, _: &Account, _: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> { unreachable!() }
        }

        let (store, account, _) = imap_seeded();
        let offline = block_on(run_sync(store.clone(), Arc::new(ProbeErrorProvider(ProviderError::Offline)), None, account.clone(), false));
        assert!(offline.stopped_offline);
        assert!(!offline.rate_limited);

        let signin = block_on(run_sync(store.clone(), Arc::new(ProbeErrorProvider(ProviderError::SignInRequired)), None, account.clone(), false));
        assert!(!signin.stopped_offline, "SignInRequired from probe must not set stopped_offline");
        assert_eq!(signin.state, Some(SyncState::SignInRequired));

        let limited = block_on(run_sync(store.clone(), Arc::new(ProbeErrorProvider(ProviderError::RateLimited("slow".into()))), None, account.clone(), false));
        assert!(!limited.stopped_offline);
        assert!(limited.rate_limited);
    }

    #[test]
    fn pollster_block_parks_until_woken_by_background_thread() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::{Context, Poll};

        struct Delayed {
            ready: Arc<AtomicBool>,
            polls: Arc<AtomicUsize>,
            started: bool,
        }
        impl Future for Delayed {
            type Output = usize;
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                self.polls.fetch_add(1, Ordering::Relaxed);
                if self.ready.load(Ordering::Acquire) {
                    return Poll::Ready(42);
                }
                if !self.started {
                    self.started = true;
                    let ready = self.ready.clone();
                    let waker = cx.waker().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(30));
                        ready.store(true, Ordering::Release);
                        waker.wake();
                    });
                }
                Poll::Pending
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let value = pollster_block(Delayed { ready: Arc::new(AtomicBool::new(false)), polls: polls.clone(), started: false });
        assert_eq!(value, 42);
        assert!(polls.load(Ordering::Relaxed) <= 3, "must park on condvar instead of spin-yielding (got {} polls)", polls.load(Ordering::Relaxed));
    }

    /// The whole read path against a real IMAP server through the store: two syncs on a
    /// store that is closed and reopened in between, like an app restart. Run with the same
    /// `OVERLOOK_IMAP_TEST_*` variables as the provider's ignored test.
    #[test]
    #[ignore]
    fn imap_account_syncs_through_the_store_across_a_restart() {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        let (Some(host), Some(user), Some(password)) = (var("OVERLOOK_IMAP_TEST_HOST"), var("OVERLOOK_IMAP_TEST_USER"), var("OVERLOOK_IMAP_TEST_PASSWORD")) else {
            panic!("set OVERLOOK_IMAP_TEST_HOST, OVERLOOK_IMAP_TEST_USER and OVERLOOK_IMAP_TEST_PASSWORD");
        };
        let security = var("OVERLOOK_IMAP_TEST_SECURITY").and_then(|s| Security::from_key(&s)).unwrap_or(Security::Tls);
        let port = var("OVERLOOK_IMAP_TEST_PORT").and_then(|p| p.parse().ok()).unwrap_or(ServerProtocol::Imap.default_port(security));
        let servers = MailServers { incoming: ServerEndpoint::new(host, port, security, user.clone()), outgoing: ServerEndpoint::new("", 0, security, user.clone()), pop3: None, imap: None, oauth: None };
        let account = Account { id: AccountId(format!("imap:{user}")), provider: ProviderKind::Imap, display_name: user.clone(), email: user, created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-imap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("overlook.sqlite");
        let provider = Arc::new(overlook_provider::imap::ImapProvider::new(servers.clone(), password.clone()).with_inbox_limit(20));

        let store = Arc::new(Store::open(&path).unwrap());
        store.upsert_account(&account).unwrap();
        store.set_servers(&account.id, &servers).unwrap();
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let labels = store.labels(&account.id).unwrap();
        assert!(labels.iter().any(|l| l.kind == LabelKind::Inbox));
        let messages = store.messages_for_account(&account.id).unwrap();
        eprintln!("first sync: {} labels, {} messages, {} folder rows", labels.len(), messages.len(), store.imap_folders(&account.id).unwrap().len());
        assert!(messages.iter().all(|m| !m.conversation_id.0.is_empty() && m.provider_id.is_some()));
        assert!(backlog(&store, &account.id).is_empty(), "every body was downloaded");
        let bodies = messages.iter().filter(|m| m.body.is_cached()).count();
        assert_eq!(bodies, messages.len(), "all bodies cached");
        let threads: std::collections::BTreeSet<_> = messages.iter().map(|m| m.conversation_id.clone()).collect();
        eprintln!("{} conversations; replies joined their parents: {}", threads.len(), messages.iter().filter(|m| m.in_reply_to.is_some()).all(|m| messages.iter().any(|p| p.rfc_message_id == m.in_reply_to && p.conversation_id == m.conversation_id) || !messages.iter().any(|p| p.rfc_message_id == m.in_reply_to)));
        if let Some((m, a)) = messages.iter().find_map(|m| m.attachments.first().map(|a| (m, a))) {
            let bytes = pollster_block(provider.fetch_attachment(&account, m, a)).unwrap();
            eprintln!("attachment {} fetched: {} bytes", a.filename, bytes.len());
            assert!(!bytes.is_empty());
        }
        drop(store);

        // "Restart": reopen the database; the checkpoint drives an incremental cycle.
        let store = Arc::new(Store::open(&path).unwrap());
        let before = store.message_count(&account.id).unwrap();
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!(store.message_count(&account.id).unwrap(), before, "a quiet cycle changes nothing");
        assert!(!store.imap_folders(&account.id).unwrap().is_empty(), "folder rows are mirrored from the checkpoint");
        eprintln!("second sync after reopen: {} downloaded, state {:?}", outcome.downloaded, outcome.state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deletions_by_provider_id_and_folder_rows_are_recorded() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert!(store.imap_folders(&account.id).unwrap().is_empty(), "the scripted checkpoint is not an IMAP checkpoint");
        let z = by_rfc(&store, "<z@x>");
        let mut cp = overlook_provider::imap::Checkpoint { version: overlook_provider::imap::Checkpoint::VERSION, ..Default::default() };
        cp.folders.insert("INBOX".into(), overlook_provider::imap::FolderCursor { kind: "inbox".into(), uidvalidity: 1, highest_uid: 3, known: "1:3".into(), delimiter: Some("/".into()), ..Default::default() });
        *provider.changes.lock().unwrap() = Some(RemoteChanges {
            deleted_provider_ids: vec![ProviderId("INBOX\u{1f}1\u{1f}3".into()), ProviderId("INBOX\u{1f}1\u{1f}99".into())],
            checkpoint: Some(cp.to_json()),
            ..Default::default()
        });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert!(store.message(&z.id).unwrap().is_none(), "resolved through the provider id");
        assert_eq!(store.message_count(&account.id).unwrap(), 2, "an unknown provider id is ignored");
        let rows = store.imap_folders(&account.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].path.as_str(), rows[0].uidvalidity, rows[0].highest_uid), ("INBOX", Some(1), 3));
    }

    #[test]
    fn applied_changes_rewrite_provider_ids() {
        let (store, account, provider) = imap_seeded();
        block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        let m = by_rfc(&store, "<z@x>");
        store.apply_change(&account.id, overlook_store::LocalChange::Archive { message_ids: vec![m.id.clone()] }).unwrap();
        *provider.applied.lock().unwrap() = AppliedChanges { provider_ids: vec![(m.id.clone(), ProviderId("Archive\u{1f}1\u{1f}3".into()), LabelId::from("imap:j:Archive"))], labels: Vec::new() };
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.applied, 1);
        let moved = store.message(&m.id).unwrap().unwrap();
        assert_eq!(moved.provider_id.as_ref().unwrap().as_str(), "Archive\u{1f}1\u{1f}3");
        assert_eq!(moved.label_ids.iter().map(|l| l.as_str()).collect::<BTreeSet<_>>(), ["imap:j:Archive"].into_iter().collect());
        assert_eq!(store.pending_count(&account.id).unwrap(), 0);
    }

    // ------------------------------------------ the real IMAP provider, fake servers

    use overlook_provider::imap::fake::{serve, FakeFolder, FakeMessage, FakeServer, FakeState};
    use overlook_provider::imap::{is_local_placeholder, ImapProvider, MessageRef};
    use overlook_provider::smtp::fake::{serve_many, Behaviour, FakeSmtp};

    struct ImapEnv {
        dir: std::path::PathBuf,
        path: std::path::PathBuf,
        imap: FakeServer,
        smtp: FakeSmtp,
        servers: MailServers,
        account: Account,
    }

    impl Drop for ImapEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn raw(from: &str, subject: &str, rfc: &str, date: &str) -> Vec<u8> {
        format!("From: {from}\r\nTo: jason@example.com\r\nSubject: {subject}\r\nMessage-ID: {rfc}\r\nDate: {date}\r\n\r\nBody of {subject}.\r\n").into_bytes()
    }

    fn imap_env(name: &str) -> ImapEnv {
        let mut state = FakeState::default();
        let mut inbox = FakeFolder::new("INBOX", &["\\HasNoChildren"], 100);
        inbox.add(FakeMessage::new(&[], "10-Oct-2026 09:00:00 +0000", raw("ada@example.com", "First", "<first@example.com>", "Sat, 10 Oct 2026 09:00:00 +0000")));
        inbox.add(FakeMessage::new(&["\\Seen"], "11-Oct-2026 09:00:00 +0000", raw("bob@example.com", "Second", "<second@example.com>", "Sun, 11 Oct 2026 09:00:00 +0000")));
        inbox.add(FakeMessage::new(&[], "12-Oct-2026 09:00:00 +0000", raw("cat@example.com", "Third", "<third@example.com>", "Mon, 12 Oct 2026 09:00:00 +0000")));
        state.folders = vec![inbox, FakeFolder::new("Sent", &["\\Sent"], 200), FakeFolder::new("Trash", &["\\Trash"], 300)];
        state.subscribed = ["INBOX", "Sent", "Trash"].into_iter().map(str::to_owned).collect();
        let imap = serve(state);
        let smtp = serve_many(Behaviour::Normal);
        let servers = MailServers {
            incoming: ServerEndpoint::new("127.0.0.1", imap.addr.port(), Security::None, "jason@example.com"),
            outgoing: ServerEndpoint::new("127.0.0.1", smtp.addr.port(), Security::None, "jason@example.com"),
            pop3: None,
            imap: None,
            oauth: None,
        };
        let account = Account { id: AccountId::from("imap:jason@example.com"), provider: ProviderKind::Imap, display_name: "Jason".into(), email: "jason@example.com".into(), created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("overlook.sqlite");
        ImapEnv { dir, path, imap, smtp, servers, account }
    }

    fn imap_provider(env: &ImapEnv) -> Arc<ImapProvider> {
        Arc::new(ImapProvider::new(env.servers.clone(), "hunter2").with_timeout(Duration::from_secs(5)).with_inbox_limit(20))
    }

    /// A provider whose server cannot be reached: the account is offline.
    fn offline_provider(env: &ImapEnv) -> Arc<ImapProvider> {
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let mut servers = env.servers.clone();
        servers.incoming = ServerEndpoint::new("127.0.0.1", dead.port(), Security::None, "jason@example.com");
        Arc::new(ImapProvider::new(servers, "hunter2").with_timeout(Duration::from_secs(2)))
    }

    fn open_store(env: &ImapEnv) -> Arc<Store> {
        let store = Arc::new(Store::open(&env.path).unwrap());
        store.upsert_account(&env.account).unwrap();
        store
    }

    fn imap_message(store: &Store, env: &ImapEnv, subject: &str) -> Message {
        store.messages_for_account(&env.account.id).unwrap().into_iter().find(|m| m.subject == subject).unwrap_or_else(|| panic!("no message {subject}"))
    }

    fn label_of(m: &Message) -> String {
        m.label_ids.iter().map(|l| l.as_str().rsplit(':').next().unwrap().to_owned()).collect::<Vec<_>>().join(",")
    }

    fn log_index(env: &ImapEnv, needle: &str) -> usize {
        let s = env.imap.lock();
        s.log.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no {needle:?} in {:?}", s.log))
    }

    #[test]
    fn imap_offline_queue_survives_a_restart_and_replays_in_order() {
        let env = imap_env("replay");
        let live = imap_provider(&env);
        let store = open_store(&env);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert!(backlog(&store, &env.account.id).is_empty());
        assert_eq!(store.message_count(&env.account.id).unwrap(), 3);

        // Offline: star and archive one message, trash another, write a reply. Everything
        // stays queued.
        let first = imap_message(&store, &env, "First");
        let second = imap_message(&store, &env, "Second");
        store.apply_change(&env.account.id, overlook_store::LocalChange::SetStarred { message_ids: vec![first.id.clone()], starred: true }).unwrap();
        store.apply_change(&env.account.id, overlook_store::LocalChange::Archive { message_ids: vec![first.id.clone()] }).unwrap();
        store.apply_change(&env.account.id, overlook_store::LocalChange::Trash { message_ids: vec![second.id.clone()] }).unwrap();
        let mut draft = Draft::new(env.account.id.clone(), DraftKind::Reply, now());
        draft.to = vec![Address::named("Ada", "ada@example.com")];
        draft.subject = "Re: First".into();
        draft.body_text = "Replying while offline.".into();
        draft.in_reply_to = Some(first.id.clone());
        draft.conversation_id = Some(first.conversation_id.clone());
        store.save_draft(&draft).unwrap();
        store.queue_send(&draft).unwrap();
        let outcome = block_on(run_sync(store.clone(), offline_provider(&env), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::Offline));
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 4);
        assert!(env.imap.lock().commands("UID STORE") == 0 && env.smtp.seen.lock().unwrap().is_empty(), "nothing reached the servers");
        drop(store);

        // Restart while offline: the queue is read back from disk, then the server is back.
        let store = open_store(&env);
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 4);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!((outcome.applied, outcome.sent.clone(), outcome.failed.clone()), (4, vec!["Re: First".to_owned()], vec![]));
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 0);
        let (star, archive, trash, append) = (log_index(&env, "UID STORE 1 +FLAGS.SILENT (\\Flagged)"), log_index(&env, "UID MOVE 1 \"Archive\""), log_index(&env, "UID MOVE 2 \"Trash\""), log_index(&env, "APPEND \"Sent\""));
        assert!(star < archive && archive < trash && trash < append, "replayed in the order they were made");
        assert_eq!(env.smtp.seen.lock().unwrap().len(), 1);
        {
            let s = env.imap.lock();
            assert!(s.has_folder("Archive"), "created on demand");
            assert!(s.folder("Archive").messages[&1].has_flag("\\Flagged"));
            assert_eq!(s.folder("INBOX").messages.keys().copied().collect::<Vec<_>>(), vec![3]);
            assert_eq!(s.folder("Trash").messages.len(), 1);
            assert_eq!(s.folder("Sent").messages.len(), 1);
        }
        let first = store.message(&first.id).unwrap().unwrap();
        let archive_validity = env.imap.lock().folder("Archive").uidvalidity;
        assert_eq!(first.provider_id, Some(MessageRef::provider_id("Archive", archive_validity, 1)), "COPYUID updated the identity at once");
        assert_eq!(label_of(&first), "Archive");
        assert!(store.labels(&env.account.id).unwrap().iter().any(|l| l.kind == LabelKind::Archive), "the created folder is a label straight away");
        let second = store.message(&second.id).unwrap().unwrap();
        assert_eq!((second.provider_id.clone(), label_of(&second)), (Some(MessageRef::provider_id("Trash", 300, 1)), "Trash".to_owned()));
        let sent = imap_message(&store, &env, "Re: First");
        assert!(sent.is_outgoing && sent.provider_id == Some(MessageRef::provider_id("Sent", 200, 1)));
        assert_eq!(label_of(&sent), "Sent");
        assert_eq!(sent.conversation_id, first.conversation_id, "the reply threads with its parent");
        assert!(store.draft(&draft.id).unwrap().is_none());

        // The next cycle sees the server's view of the same moves and changes nothing.
        let before = store.message_count(&env.account.id).unwrap();
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!(store.message_count(&env.account.id).unwrap(), before, "no duplicates after the moves and the Sent copy");
        let sent = imap_message(&store, &env, "Re: First");
        assert!(sent.body.is_cached(), "the Sent copy kept its body");
        assert_eq!(label_of(&imap_message(&store, &env, "First")), "Archive");
        let rows = store.imap_folders(&env.account.id).unwrap();
        assert!(rows.iter().any(|r| r.path == "Archive"), "the checkpoint tracks the new folder: {rows:?}");
    }

    #[test]
    fn imap_replay_after_a_crash_between_server_success_and_local_commit() {
        let env = imap_env("crash");
        let live = imap_provider(&env);
        let store = open_store(&env);
        block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        let third = imap_message(&store, &env, "Third");
        store.apply_change(&env.account.id, overlook_store::LocalChange::Archive { message_ids: vec![third.id.clone()] }).unwrap();
        let labels = store.labels(&env.account.id).unwrap();
        let op = store.pending_operations(&env.account.id).unwrap().remove(0);
        // The server applied the move, then the process died before the store heard.
        let applied = pollster_block(live.apply(&env.account, &op, &[third.clone()], &labels)).unwrap();
        assert_eq!(applied.provider_ids.len(), 1);
        assert_eq!(store.message(&third.id).unwrap().unwrap().provider_id, third.provider_id, "nothing committed locally");
        drop(store);

        let store = open_store(&env);
        let fresh = imap_provider(&env);
        let outcome = block_on(run_sync(store.clone(), fresh.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!(outcome.applied, 1);
        let s = env.imap.lock();
        assert_eq!(s.folder("Archive").messages.len(), 1, "one copy, found again by Message-ID");
        assert_eq!(s.commands("UID MOVE"), 3, "the first attempt's TRYCREATE retry, then the replay: {:?}", s.log);
        let validity = s.folder("Archive").uidvalidity;
        drop(s);
        let third = store.message(&third.id).unwrap().unwrap();
        assert_eq!((third.provider_id.clone(), label_of(&third)), (Some(MessageRef::provider_id("Archive", validity, 1)), "Archive".to_owned()));
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 0);
        assert_eq!(store.message_count(&env.account.id).unwrap(), 3);
    }

    #[test]
    fn imap_restarted_send_reconciles_an_existing_sent_copy() {
        let env = imap_env("send-restart-delivered");
        let live = imap_provider(&env);
        let store = open_store(&env);
        block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        let draft = queued_draft(&store, &env.account);
        let op = store.pending_operations(&env.account.id).unwrap().remove(0);
        let (claimed, reconcile) = store.claim_send(&op, 0).unwrap().unwrap();
        assert!(!reconcile);
        let labels = store.labels(&env.account.id).unwrap();
        let context = SendContext {
            sent_label: labels.iter().find(|l| l.kind == LabelKind::Sent).map(|l| l.id.clone()),
            labels,
            ..Default::default()
        };
        // Simulate the owner exiting after SMTP accepts the message and before complete_send.
        block_on(live.send(&env.account, &claimed, context)).unwrap();
        drop(store);

        let store = open_store(&env);
        let outcome = block_on(run_sync(store.clone(), imap_provider(&env), None, env.account.clone(), false));
        assert_eq!(outcome.sent, vec![draft.subject.clone()]);
        assert_eq!(env.smtp.seen.lock().unwrap().len(), 1);
        assert_eq!(env.imap.lock().folder("Sent").messages.len(), 1);
        assert!(store.draft(&draft.id).unwrap().is_none());
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 0);
    }

    #[test]
    fn imap_restarted_send_without_confirmation_stays_uncertain() {
        let env = imap_env("send-restart-unknown");
        let live = imap_provider(&env);
        let store = open_store(&env);
        block_on(run_sync(store.clone(), live, None, env.account.clone(), false));
        let draft = queued_draft(&store, &env.account);
        let op = store.pending_operations(&env.account.id).unwrap().remove(0);
        // An older owner could exit between writing the operation and draft states.
        store.set_operation_state(&op.id, OperationState::InFlight, None).unwrap();
        drop(store);

        let store = open_store(&env);
        let outcome = block_on(run_sync(store.clone(), imap_provider(&env), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert!(outcome.sent.is_empty());
        assert!(env.smtp.seen.lock().unwrap().is_empty());
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        assert_eq!(store.pending_operations(&env.account.id).unwrap()[0].state, OperationState::Uncertain);
    }

    #[test]
    fn imap_uncertain_send_waits_for_the_user_without_blocking_other_changes() {
        let env = imap_env("uncertain");
        let live = imap_provider(&env);
        let store = open_store(&env);
        block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        let draft = queued_draft(&store, &env.account);
        env.smtp.set(Behaviour::DropAfterData);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.uncertain, vec!["Agenda".to_owned()]);
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);

        // The next cycle cannot find a copy in Sent: the send stays uncertain, is not
        // repeated, and a change queued behind it still goes through.
        env.smtp.set(Behaviour::Normal);
        let first = imap_message(&store, &env, "First");
        store.apply_change(&env.account.id, overlook_store::LocalChange::SetRead { message_ids: vec![first.id.clone()], read: true }).unwrap();
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!((outcome.applied, outcome.sent.len(), outcome.uncertain.len()), (1, 0, 0));
        assert_eq!(env.smtp.seen.lock().unwrap().len(), 1, "not sent again on its own");
        assert!(env.imap.lock().folder("INBOX").messages[&1].has_flag("\\Seen"));
        let ops = store.pending_operations(&env.account.id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!((ops[0].state, ops[0].last_error.as_deref()), (OperationState::Uncertain, Some(UNCERTAIN_SEND_WORDING)));
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);

        // "Send again": a fresh attempt that succeeds and lands in Sent.
        store.resend(&draft.account_id, &draft.id).unwrap();
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Queued);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.sent, vec!["Agenda".to_owned()]);
        assert_eq!(env.smtp.seen.lock().unwrap().len(), 2);
        assert_eq!(env.imap.lock().folder("Sent").messages.len(), 1);
        assert!(store.draft(&draft.id).unwrap().is_none());
        assert_eq!(store.messages_for_account(&env.account.id).unwrap().iter().filter(|m| m.is_outgoing).count(), 1);

        // "Discard": the draft and its send are gone.
        let draft = queued_draft(&store, &env.account);
        env.smtp.set(Behaviour::DropAfterData);
        block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        store.discard_send(&draft.account_id, &draft.id).unwrap();
        assert!(store.draft(&draft.id).unwrap().is_none());
        assert_eq!(store.pending_count(&env.account.id).unwrap(), 0);
        env.smtp.set(Behaviour::Normal);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!((outcome.state, outcome.sent.len()), (Some(SyncState::UpToDate), 0));
        assert_eq!(env.smtp.seen.lock().unwrap().len(), 3, "the discarded message was never sent again");
    }

    #[test]
    fn imap_local_sent_copy_is_replaced_by_the_server_copy() {
        let env = imap_env("sentcopy");
        let live = imap_provider(&env);
        let store = open_store(&env);
        block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        let draft = queued_draft(&store, &env.account);
        env.imap.lock().fail_next = Some(("APPEND".into(), "NO [OVERQUOTA] Quota exceeded".into()));
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.sent, vec!["Agenda".to_owned()]);
        let local = imap_message(&store, &env, "Agenda");
        assert!(local.provider_id.as_ref().is_some_and(is_local_placeholder));
        assert_eq!(label_of(&local), "Sent");

        // The server copy shows up later (a retried APPEND elsewhere, or another client):
        // it is the same message, not a second one.
        let rfc = local.rfc_message_id.clone().unwrap();
        env.smtp.wait_for_connections(1);
        let data = env.smtp.messages().remove(0);
        env.imap.lock().folder_mut("Sent").add(FakeMessage::new(&["\\Seen"], "14-Oct-2026 12:00:00 +0000", data));
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, env.account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let sent: Vec<Message> = store.messages_for_account(&env.account.id).unwrap().into_iter().filter(|m| m.subject == "Agenda").collect();
        assert_eq!(sent.len(), 1, "de-duplicated by Message-ID");
        assert_eq!((sent[0].id.clone(), sent[0].provider_id.clone(), sent[0].rfc_message_id.clone()), (local.id, Some(MessageRef::provider_id("Sent", 200, 1)), Some(rfc)));
        assert!(sent[0].body.is_cached() && sent[0].is_outgoing);
        let _ = draft;
    }

    // ------------------------------------------- the spike servers (manual, ignored)

    /// A raw IMAP or SMTP client for the spike script: another mail client, or its fault
    /// injection (`XDROPAFTER`, `XFAILNEXT`, `XDROPAFTERDATA`).
    struct Raw {
        reader: std::io::BufReader<std::net::TcpStream>,
        writer: std::net::TcpStream,
        tag: u32,
    }

    impl Raw {
        fn connect(port: u16) -> Self {
            let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("spike server running");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut raw = Self { reader: std::io::BufReader::new(stream.try_clone().unwrap()), writer: stream, tag: 0 };
            raw.line();
            raw
        }

        fn line(&mut self) -> String {
            use std::io::BufRead;
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
            line.trim_end().to_owned()
        }

        /// Sends an IMAP command and returns the untagged lines before its OK.
        fn imap(&mut self, command: &str) -> Vec<String> {
            use std::io::Write;
            self.tag += 1;
            let tag = format!("x{}", self.tag);
            self.writer.write_all(format!("{tag} {command}\r\n").as_bytes()).unwrap();
            let mut lines = Vec::new();
            loop {
                let l = self.line();
                if let Some(rest) = l.strip_prefix(&format!("{tag} ")) {
                    assert!(rest.starts_with("OK"), "{command}: {l}");
                    return lines;
                }
                lines.push(l);
            }
        }

        fn imap_login(port: u16) -> Self {
            let mut raw = Self::connect(port);
            raw.imap("LOGIN spike secret");
            raw
        }

        /// UIDs in `folder` carrying this Message-ID.
        fn search(&mut self, folder: &str, rfc: &str) -> Vec<u32> {
            self.imap(&format!("SELECT \"{folder}\""));
            let lines = self.imap(&format!("UID SEARCH HEADER Message-ID \"{rfc}\""));
            lines.iter().find_map(|l| l.strip_prefix("* SEARCH")).map(|rest| rest.split_whitespace().filter_map(|u| u.parse().ok()).collect()).unwrap_or_default()
        }

        fn smtp(&mut self, command: &str) -> String {
            use std::io::Write;
            self.writer.write_all(format!("{command}\r\n").as_bytes()).unwrap();
            self.line()
        }
    }

    /// IDLE against `scripts/spike-mail-servers.py` (start it first): a watcher on its own
    /// connection reports new mail within seconds of `XDELIVER`, and the sync that follows
    /// stores the message with its body. Run with
    /// `cargo test -p overlook imap_idle -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn imap_idle_delivers_new_mail_against_the_spike_servers() {
        use overlook_provider::imap::idle::IdleEvent;
        let imap_port: u16 = std::env::var("OVERLOOK_SPIKE_IMAP_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(1143);
        let servers = MailServers { incoming: ServerEndpoint::new("127.0.0.1", imap_port, Security::None, "spike"), outgoing: ServerEndpoint::new("127.0.0.1", 2525, Security::None, "spike"), pop3: None, imap: None, oauth: None };
        let account = Account { id: AccountId::from("imap:spike@example.com"), provider: ProviderKind::Imap, display_name: "Spike".into(), email: "spike@example.com".into(), created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-spike-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("overlook.sqlite")).unwrap());
        store.upsert_account(&account).unwrap();
        store.set_servers(&account.id, &servers).unwrap();
        let live = Arc::new(ImapProvider::new(servers, "secret").with_timeout(Duration::from_secs(5)).with_inbox_limit(20));
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        eprintln!("capabilities: {:?}", live.capabilities());

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = live.idle_watcher(move |event| {
            let _ = tx.send(event);
        });
        std::thread::sleep(Duration::from_secs(1));
        assert!(rx.try_recv().is_err(), "nothing to report yet");
        let subject = format!("Idle delivery {}", std::process::id());
        let started = std::time::Instant::now();
        Raw::connect(imap_port).imap(&format!("XDELIVER {subject}"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(IdleEvent::Changed));
        let latency = started.elapsed();
        assert!(latency < Duration::from_secs(5), "reported after {latency:?}");
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let delivered = store.messages_for_account(&account.id).unwrap().into_iter().find(|m| m.subject == subject).expect("the delivered message is in the store");
        assert!(delivered.body.is_cached() && delivered.label_ids.iter().any(|l| l.as_str().ends_with(":INBOX")));
        eprintln!("IDLE reported the delivery after {latency:?}; the following sync stored {:?} (sync took {:?})", delivered.subject, started.elapsed() - latency);
        watcher.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The plan's M3 exit criterion against `scripts/spike-mail-servers.py` (start it first;
    /// it keeps state between runs, so use a fresh process per run). Run with
    /// `cargo test -p overlook imap_exit_criteria -- --ignored --nocapture`; optional
    /// `OVERLOOK_SPIKE_IMAP_PORT` / `OVERLOOK_SPIKE_SMTP_PORT` (1143 / 2525).
    #[test]
    #[ignore]
    fn imap_exit_criteria_against_the_spike_servers() {
        let port = |name: &str, default: u16| std::env::var(name).ok().and_then(|p| p.parse().ok()).unwrap_or(default);
        let (imap_port, smtp_port) = (port("OVERLOOK_SPIKE_IMAP_PORT", 1143), port("OVERLOOK_SPIKE_SMTP_PORT", 2525));
        let servers = MailServers {
            incoming: ServerEndpoint::new("127.0.0.1", imap_port, Security::None, "spike"),
            outgoing: ServerEndpoint::new("127.0.0.1", smtp_port, Security::None, "spike"),
            pop3: None,
            imap: None,
            oauth: None,
        };
        let account = Account { id: AccountId::from("imap:spike@example.com"), provider: ProviderKind::Imap, display_name: "Spike".into(), email: "spike@example.com".into(), created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-spike-m3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("overlook.sqlite");
        let live = Arc::new(ImapProvider::new(servers.clone(), "secret").with_timeout(Duration::from_secs(5)).with_inbox_limit(20));
        let open = || {
            let store = Arc::new(Store::open(&path).unwrap());
            store.upsert_account(&account).unwrap();
            store.set_servers(&account.id, &servers).unwrap();
            store
        };
        let find = |store: &Store, rfc: &str| store.message_by_rfc_id(&account.id, rfc).unwrap().unwrap_or_else(|| panic!("no message {rfc}"));
        let folder_of = |m: &Message| MessageRef::parse(m.provider_id.as_ref().unwrap()).unwrap().folder;
        let pid = std::process::id();

        let store = open();
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let baseline = store.message_count(&account.id).unwrap();
        eprintln!("initial sync: {baseline} messages");

        // 1. Disconnect during a download: new mail arrives, both attempts to fetch it die.
        let new_rfc = format!("<new-{pid}@example.com>");
        let new_raw = format!("From: late@example.com\r\nTo: spike@example.com\r\nSubject: Arrived late {pid}\r\nMessage-ID: {new_rfc}\r\nDate: Wed, 14 Oct 2026 12:00:00 +0000\r\n\r\nLate body.\r\n");
        {
            use std::io::Write;
            let mut other = Raw::imap_login(imap_port);
            other.tag += 1;
            other.writer.write_all(format!("x{} APPEND \"INBOX\" () {{{}}}\r\n", other.tag, new_raw.len()).as_bytes()).unwrap();
            assert!(other.line().starts_with('+'));
            other.writer.write_all(new_raw.as_bytes()).unwrap();
            other.writer.write_all(b"\r\n").unwrap();
            assert!(other.line().contains("APPENDUID"));
        }
        Raw::connect(imap_port).imap("XDROPAFTER UID FETCH 2");
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::Offline), "both fetch attempts were cut: {outcome:?}");
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let late = find(&store, &new_rfc);
        assert!(late.body.is_cached(), "resumed where it left off");
        assert_eq!(store.message_count(&account.id).unwrap(), baseline + 1);
        eprintln!("1. disconnect during download: recovered on the next sync");

        // 2. Disconnect during a move: the server moves, the reply is lost, the retry finds
        // the message in the (newly created) Archive folder.
        let plain = find(&store, "<plain-1@example.com>");
        store.apply_change(&account.id, overlook_store::LocalChange::SetStarred { message_ids: vec![plain.id.clone()], starred: true }).unwrap();
        store.apply_change(&account.id, overlook_store::LocalChange::Archive { message_ids: vec![plain.id.clone()] }).unwrap();
        Raw::connect(imap_port).imap("XDROPAFTER UID MOVE");
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!((outcome.state.clone(), outcome.applied), (Some(SyncState::UpToDate), 2), "{outcome:?}");
        let plain = store.message(&plain.id).unwrap().unwrap();
        assert_eq!(folder_of(&plain), "Archive");
        assert!(plain.label_ids.iter().any(|l| l.as_str().ends_with(":Archive")));
        assert_eq!(Raw::imap_login(imap_port).search("Archive", "<plain-1@example.com>").len(), 1, "one copy on the server");
        assert!(Raw::imap_login(imap_port).search("INBOX", "<plain-1@example.com>").is_empty());
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert_eq!(store.message_count(&account.id).unwrap(), baseline + 1, "the move did not duplicate or lose anything");
        assert!(store.labels(&account.id).unwrap().iter().any(|l| l.kind == LabelKind::Archive));
        eprintln!("2. disconnect during a move: converged, Archive created on demand");

        // 3. Disconnect during a send: uncertain until the user sends again.
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, now());
        draft.to = vec![Address::named("Maya", "maya@northstar.example")];
        draft.subject = format!("Spike send {pid}");
        draft.body_text = "Sent through the spike servers.".into();
        store.save_draft(&draft).unwrap();
        store.queue_send(&draft).unwrap();
        let rfc = overlook_provider::draft_message_id(&draft);
        assert!(Raw::connect(smtp_port).smtp("XDROPAFTERDATA").starts_with("250"));
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.uncertain, vec![draft.subject.clone()], "{outcome:?}");
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!((outcome.state.clone(), outcome.sent.len()), (Some(SyncState::UpToDate), 0), "{outcome:?}");
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        assert!(Raw::imap_login(imap_port).search("Sent", &rfc).is_empty(), "nothing in Sent yet");
        store.resend(&draft.account_id, &draft.id).unwrap();
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.sent, vec![draft.subject.clone()], "{outcome:?}");
        let on_server = Raw::imap_login(imap_port).search("Sent", &rfc);
        assert_eq!(on_server.len(), 1);
        let sent = find(&store, &rfc);
        assert_eq!(folder_of(&sent), "Sent");
        assert!(sent.label_ids.iter().any(|l| l.as_str().ends_with(":Sent")) && sent.is_outgoing);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        let again = find(&store, &rfc);
        assert_eq!((again.id.clone(), again.body.is_cached(), again.label_ids.len()), (sent.id.clone(), true, 1), "the Sent copy is one message after the next sync");
        eprintln!("3. disconnect during a send: uncertain, then sent again and in Sent with the Sent label");

        // 4. Restart while offline: queued changes survive the restart and replay in order.
        let contract = find(&store, "<work-1@example.com>");
        let invite = find(&store, "<invite-3@example.com>");
        store.apply_change(&account.id, overlook_store::LocalChange::SetRead { message_ids: vec![invite.id.clone()], read: true }).unwrap();
        store.apply_change(&account.id, overlook_store::LocalChange::Trash { message_ids: vec![contract.id.clone()] }).unwrap();
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let mut unreachable = servers.clone();
        unreachable.incoming = ServerEndpoint::new("127.0.0.1", dead.port(), Security::None, "spike");
        let offline = Arc::new(ImapProvider::new(unreachable, "secret").with_timeout(Duration::from_secs(2)));
        let outcome = block_on(run_sync(store.clone(), offline, None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::Offline));
        assert_eq!(store.pending_count(&account.id).unwrap(), 2);
        drop(store);
        let store = open();
        assert_eq!(store.pending_count(&account.id).unwrap(), 2);
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!((outcome.state.clone(), outcome.applied), (Some(SyncState::UpToDate), 2), "{outcome:?}");
        assert_eq!(folder_of(&store.message(&contract.id).unwrap().unwrap()), "Trash");
        assert_eq!(Raw::imap_login(imap_port).search("Trash", "<work-1@example.com>").len(), 1);
        eprintln!("4. restart while offline: the queue replayed after the restart");

        // 5. The same folder changed from another client: a flag and a move made elsewhere
        // show up locally without duplicates.
        let multi = find(&store, "<multi-2@example.com>");
        let late = find(&store, &new_rfc);
        let (multi_uid, late_uid) = (MessageRef::parse(multi.provider_id.as_ref().unwrap()).unwrap().uid, MessageRef::parse(late.provider_id.as_ref().unwrap()).unwrap().uid);
        {
            let mut other = Raw::imap_login(imap_port);
            other.imap("SELECT \"INBOX\"");
            other.imap(&format!("UID STORE {late_uid} +FLAGS (\\Seen)"));
            other.imap(&format!("UID MOVE {multi_uid} \"Work/Clients\""));
        }
        let before = store.message_count(&account.id).unwrap();
        let outcome = block_on(run_sync(store.clone(), live.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
        assert!(store.message(&late.id).unwrap().unwrap().is_read, "the flag set elsewhere arrived");
        let moved = store.message(&multi.id).unwrap().unwrap();
        assert_eq!(folder_of(&moved), "Work/Clients", "the move made elsewhere kept the local id");
        assert_eq!(moved.conversation_id, multi.conversation_id);
        assert_eq!(store.message_count(&account.id).unwrap(), before);
        eprintln!("5. folder changed from another client: flag and move reflected, no duplicates");

        live.disconnect();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------ the real POP3 provider, fake servers

    mod pop3 {
        use super::*;
        use overlook_provider::pop3::fake::{serve as serve_pop3, FakeMessage as PopMessage, FakeServer as PopServer, FakeState as PopState};
        use overlook_provider::pop3::{is_sent_copy, Pop3Provider};

        struct PopEnv {
            dir: std::path::PathBuf,
            pop3: PopServer,
            smtp: FakeSmtp,
            account: Account,
        }

        impl Drop for PopEnv {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn pop_raw(from: &str, subject: &str, rfc: &str, date: &str) -> Vec<u8> {
            format!("From: {from}\r\nTo: jason@example.com\r\nSubject: {subject}\r\nMessage-ID: {rfc}\r\nDate: {date}\r\n\r\nBody of {subject}.\r\n").into_bytes()
        }

        fn pop_env(name: &str) -> PopEnv {
            let mut state = PopState::default();
            state.add(PopMessage::new("U1", pop_raw("ada@example.com", "First", "<first@example.com>", "Sat, 10 Oct 2026 09:00:00 +0000")));
            state.add(PopMessage::new("U2", pop_raw("bob@example.com", "Second", "<second@example.com>", "Sun, 11 Oct 2026 09:00:00 +0000")));
            let mut reply = pop_raw("ada@example.com", "Re: First", "<third@example.com>", "Mon, 12 Oct 2026 09:00:00 +0000");
            let headers_end = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            reply.splice(headers_end..headers_end, b"\r\nIn-Reply-To: <first@example.com>\r\nReferences: <first@example.com>".iter().copied());
            state.add(PopMessage::new("U3", reply));
            let pop3 = serve_pop3(state);
            let smtp = serve_many(Behaviour::Normal);
            let account = Account { id: AccountId::from("pop3:jason@example.com"), provider: ProviderKind::Pop3, display_name: "Jason".into(), email: "jason@example.com".into(), created_at: 0 };
            let dir = std::env::temp_dir().join(format!("overlook-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            PopEnv { dir, pop3, smtp, account }
        }

        fn pop_servers(env: &PopEnv, policy: Option<Pop3Policy>) -> MailServers {
            MailServers {
                incoming: ServerEndpoint::new("127.0.0.1", env.pop3.addr.port(), Security::None, "jason@example.com"),
                outgoing: ServerEndpoint::new("127.0.0.1", env.smtp.addr.port(), Security::None, "jason@example.com"),
                pop3: policy,
                imap: None,
                oauth: None,
            }
        }

        fn pop_provider(env: &PopEnv, policy: Option<Pop3Policy>) -> Arc<Pop3Provider> {
            Arc::new(Pop3Provider::new(pop_servers(env, policy), "hunter2", env.dir.join("raw")).with_timeout(Duration::from_secs(5)))
        }

        fn pop_store(env: &PopEnv) -> Arc<Store> {
            let store = Arc::new(Store::open(&env.dir.join("overlook.sqlite")).unwrap());
            store.upsert_account(&env.account).unwrap();
            store
        }

        fn imap_message_named(store: &Store, account: &AccountId, subject: &str) -> Message {
            store.messages_for_account(account).unwrap().into_iter().find(|m| m.subject == subject && !m.is_outgoing).unwrap_or_else(|| panic!("no message {subject}"))
        }

        fn subjects(store: &Store, env: &PopEnv) -> Vec<String> {
            let mut s: Vec<String> = store.messages_for_account(&env.account.id).unwrap().into_iter().map(|m| m.subject).collect();
            s.sort();
            s
        }

        #[test]
        fn pop3_account_downloads_once_and_never_duplicates_across_polls_and_restarts() {
            let env = pop_env("pop3-once");
            let provider = pop_provider(&env, None);
            let store = pop_store(&env);
            let outcome = block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
            assert_eq!(subjects(&store, &env), vec!["First", "Re: First", "Second"]);
            assert!(backlog(&store, &env.account.id).is_empty());
            let labels = store.labels(&env.account.id).unwrap();
            assert_eq!(labels.iter().map(|l| (l.kind, l.provider_id.is_none())).collect::<Vec<_>>(), vec![(LabelKind::Inbox, true), (LabelKind::Sent, true), (LabelKind::Archive, true), (LabelKind::Trash, true)]);
            let first = imap_message_named(&store, &env.account.id, "First");
            let reply = imap_message_named(&store, &env.account.id, "Re: First");
            assert_eq!(first.conversation_id, reply.conversation_id, "threaded by References");
            assert_eq!(first.label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["pop3:jason@example.com:inbox"]);
            assert!(!first.is_read);
            assert!(env.dir.join("raw").join(format!("{}.eml", first.id.as_str().replace([':', '/'], "_"))).exists());
            let mut seen: Vec<String> = store.pop3_seen(&env.account.id).unwrap().into_iter().map(|r| r.uidl).collect();
            seen.sort();
            assert_eq!(seen, vec!["U1", "U2", "U3"]);

            // Poll again, several times: nothing new, nothing doubled.
            for _ in 0..3 {
                let outcome = block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
                assert_eq!((outcome.state, outcome.downloaded), (Some(SyncState::UpToDate), 0));
            }
            assert_eq!(store.message_count(&env.account.id).unwrap(), 3);
            assert_eq!(env.pop3.lock().commands("RETR"), 3);

            // Read one, then restart with a fresh provider and a reopened store; new mail arrives.
            store.apply_change(&env.account.id, overlook_store::LocalChange::SetRead { message_ids: vec![first.id.clone()], read: true }).unwrap();
            drop(store);
            env.pop3.lock().add(PopMessage::new("U4", pop_raw("new@example.com", "Fourth", "<fourth@example.com>", "Tue, 13 Oct 2026 09:00:00 +0000")));
            let store = pop_store(&env);
            let restarted = pop_provider(&env, None);
            let outcome = block_on(run_sync(store.clone(), restarted.clone(), None, env.account.clone(), false));
            assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
            assert_eq!(store.message_count(&env.account.id).unwrap(), 4);
            assert!(store.message(&first.id).unwrap().unwrap().is_read, "local flags survive the replayed SetRead and the restart");
            assert_eq!(store.pending_count(&env.account.id).unwrap(), 0, "a local-only operation is applied at once");
            assert_eq!(env.pop3.lock().commands("RETR"), 4);
            assert!(env.pop3.lock().deleted.is_empty(), "the default policy leaves mail on the server");
        }

        #[test]
        fn pop3_retention_honours_leave_on_server_and_delete_after_days() {
            let env = pop_env("pop3-retention");
            let store = pop_store(&env);
            let delete_now = pop_provider(&env, Some(Pop3Policy { leave_on_server: false, ..Default::default() }));
            block_on(run_sync(store.clone(), delete_now.clone(), None, env.account.clone(), false));
            assert_eq!(store.message_count(&env.account.id).unwrap(), 3);
            assert!(env.pop3.lock().deleted.is_empty(), "deletion waits for the next cycle, after the store committed");
            block_on(run_sync(store.clone(), delete_now.clone(), None, env.account.clone(), false));
            {
                let s = env.pop3.lock();
                assert!(s.uidls().is_empty(), "every downloaded message was deleted from the server");
                assert_eq!(s.deleted.len(), 3);
            }
            assert_eq!(store.message_count(&env.account.id).unwrap(), 3, "and all of them stay local");
            assert!(store.pop3_seen(&env.account.id).unwrap().iter().all(|r| r.deleted_on_server));

            // delete_after_days on a fresh account: nothing goes until the entry is old enough.
            let env2 = pop_env("pop3-days");
            let store2 = pop_store(&env2);
            let after_30 = pop_provider(&env2, Some(Pop3Policy { delete_after_days: Some(30), ..Default::default() }));
            block_on(run_sync(store2.clone(), after_30.clone(), None, env2.account.clone(), false));
            block_on(run_sync(store2.clone(), after_30.clone(), None, env2.account.clone(), false));
            assert_eq!(env2.pop3.lock().uidls().len(), 3);
            // Age one entry by editing the stored checkpoint, as time would.
            let cp = store2.checkpoint(&env2.account.id).unwrap().unwrap();
            let mut parsed = overlook_provider::pop3::Checkpoint::parse(&cp).unwrap();
            parsed.entries.get_mut("U1").unwrap().seen_at -= 31 * 86_400_000;
            store2.set_checkpoint(&env2.account.id, Some(&parsed.to_json())).unwrap();
            let fresh = pop_provider(&env2, Some(Pop3Policy { delete_after_days: Some(30), ..Default::default() }));
            block_on(run_sync(store2.clone(), fresh, None, env2.account.clone(), false));
            assert_eq!(env2.pop3.lock().deleted, vec!["U1"]);
            assert_eq!(store2.message_count(&env2.account.id).unwrap(), 3);
        }

        #[test]
        fn pop3_trash_deletes_on_the_server_when_asked_and_sends_through_smtp() {
            let env = pop_env("pop3-trash-send");
            let store = pop_store(&env);
            let provider = pop_provider(&env, Some(Pop3Policy { delete_on_server_when_trashed: true, ..Default::default() }));
            block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            let second = imap_message_named(&store, &env.account.id, "Second");
            store.apply_change(&env.account.id, overlook_store::LocalChange::Trash { message_ids: vec![second.id.clone()] }).unwrap();
            let first = imap_message_named(&store, &env.account.id, "First");
            store.apply_change(&env.account.id, overlook_store::LocalChange::Archive { message_ids: vec![first.id.clone()] }).unwrap();
            let mut draft = Draft::new(env.account.id.clone(), DraftKind::Reply, now());
            draft.to = vec![Address::named("Ada", "ada@example.com")];
            draft.subject = "Re: First".into();
            draft.body_text = "Replying.".into();
            draft.in_reply_to = Some(first.id.clone());
            draft.conversation_id = Some(first.conversation_id.clone());
            store.save_draft(&draft).unwrap();
            store.queue_send(&draft).unwrap();

            let outcome = block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
            assert_eq!((outcome.applied, outcome.sent.clone(), outcome.failed.clone()), (3, vec!["Re: First".to_owned()], vec![]));
            assert_eq!(env.pop3.lock().deleted, vec!["U2"], "only the trashed message left the server");
            assert_eq!(store.message(&second.id).unwrap().unwrap().label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["pop3:jason@example.com:trash"]);
            assert!(store.message(&first.id).unwrap().unwrap().label_ids.is_empty(), "archived = out of the Inbox, as for Gmail");
            let archived = store.conversations(&env.account.id, "jason@example.com", &overlook_store::MailboxView::Kind(LabelKind::Archive), overlook_store::ListFilter::All, None).unwrap();
            assert!(archived.iter().any(|c| c.id == first.conversation_id), "shown in the Archive view");
            assert_eq!(env.smtp.seen.lock().unwrap().len(), 1);
            let sent = imap_message_named(&store, &env.account.id, "Re: First");
            let sent = store.messages_for_account(&env.account.id).unwrap().into_iter().find(|m| m.is_outgoing && m.subject == "Re: First").unwrap_or(sent);
            assert!(sent.provider_id.as_ref().is_some_and(is_sent_copy));
            assert_eq!(sent.label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["pop3:jason@example.com:sent"]);
            assert_eq!(sent.conversation_id, first.conversation_id, "the reply threads with the original");
            assert_eq!(store.drafts(&env.account.id, true).unwrap().len(), 0, "the draft left the Outbox");
            assert_eq!(store.message_count(&env.account.id).unwrap(), 4);

            // Another poll: the Trash and Archive labels hold, the sent copy is not re-downloaded.
            block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            assert_eq!(store.message_count(&env.account.id).unwrap(), 4);
            assert_eq!(store.message(&second.id).unwrap().unwrap().label_ids.len(), 1);

            // An uncertain send stays Uncertain for the user (nothing to reconcile against).
            env.smtp.set(Behaviour::DropAfterData);
            let mut draft2 = Draft::new(env.account.id.clone(), DraftKind::New, now());
            draft2.to = vec![Address::named("Bob", "bob@example.com")];
            draft2.subject = "Uncertain".into();
            draft2.body_text = "?".into();
            store.save_draft(&draft2).unwrap();
            store.queue_send(&draft2).unwrap();
            let outcome = block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            assert_eq!(outcome.uncertain, vec!["Uncertain".to_owned()]);
            env.smtp.set(Behaviour::Normal);
            let outcome = block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            assert!(outcome.sent.is_empty(), "not resent on its own");
            assert_eq!(store.drafts(&env.account.id, true).unwrap()[0].state, DraftState::Uncertain);
        }

        /// The plan's M4 exit criterion against `scripts/spike-mail-servers.py` (start it
        /// first; it keeps state between runs, so use a fresh process per run). Run with
        /// `cargo test -p overlook pop3_exit_criteria -- --ignored --nocapture`; optional
        /// `OVERLOOK_SPIKE_POP3_PORT` / `OVERLOOK_SPIKE_SMTP_PORT` (1110 / 2525). Downloads
        /// the maildrop once, polls without duplicates, sends through SMTP, honours
        /// delete-after-N-days and then leave-on-server off (the spike's INBOX ends empty),
        /// and writes a backup that opens on a clean directory.
        #[test]
        #[ignore]
        fn pop3_exit_criteria_against_the_spike_servers() {
            let port = |name: &str, default: u16| std::env::var(name).ok().and_then(|p| p.parse().ok()).unwrap_or(default);
            let (pop3_port, smtp_port) = (port("OVERLOOK_SPIKE_POP3_PORT", 1110), port("OVERLOOK_SPIKE_SMTP_PORT", 2525));
            let servers = |policy: Option<Pop3Policy>| MailServers {
                incoming: ServerEndpoint::new("127.0.0.1", pop3_port, Security::None, "spike"),
                outgoing: ServerEndpoint::new("127.0.0.1", smtp_port, Security::None, "spike"),
                pop3: policy,
                imap: None,
                oauth: None,
            };
            let account = Account { id: AccountId::from("pop3:spike@example.com"), provider: ProviderKind::Pop3, display_name: "Spike".into(), email: "spike@example.com".into(), created_at: 0 };
            let dir = std::env::temp_dir().join(format!("overlook-spike-m4-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let provider = |policy: Option<Pop3Policy>| Arc::new(Pop3Provider::new(servers(policy), "secret", dir.join("raw")).with_timeout(Duration::from_secs(5)));
            let store = Arc::new(Store::open(&dir.join("overlook.sqlite")).unwrap());
            store.upsert_account(&account).unwrap();

            let keep = provider(None);
            let outcome = block_on(run_sync(store.clone(), keep.clone(), None, account.clone(), false));
            assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
            let count = store.message_count(&account.id).unwrap();
            eprintln!("initial download: {count} messages, {} .eml files", std::fs::read_dir(dir.join("raw")).map(|d| d.count()).unwrap_or(0));
            assert!(count >= 3);
            for _ in 0..2 {
                let outcome = block_on(run_sync(store.clone(), keep.clone(), None, account.clone(), false));
                assert_eq!((outcome.state, outcome.downloaded), (Some(SyncState::UpToDate), 0), "repeated polls download nothing");
            }
            assert_eq!(store.message_count(&account.id).unwrap(), count);
            let restarted = provider(None);
            block_on(run_sync(store.clone(), restarted, None, account.clone(), false));
            assert_eq!(store.message_count(&account.id).unwrap(), count, "a fresh provider reads the ledger from the checkpoint");
            eprintln!("repeated polls: still {count} messages");

            // Send through SMTP: the Sent copy is local.
            let mut draft = Draft::new(account.id.clone(), DraftKind::New, now());
            draft.to = vec![Address::named("Ada", "ada@example.com")];
            draft.subject = format!("From POP3 {}", std::process::id());
            draft.body_text = "Sent through the spike SMTP.".into();
            store.save_draft(&draft).unwrap();
            store.queue_send(&draft).unwrap();
            let outcome = block_on(run_sync(store.clone(), keep.clone(), None, account.clone(), false));
            assert_eq!(outcome.sent, vec![draft.subject.clone()], "{outcome:?}");
            let sent = store.messages_for_account(&account.id).unwrap().into_iter().find(|m| m.subject == draft.subject).unwrap();
            assert!(sent.label_ids.iter().any(|l| l.as_str().ends_with(":sent")));
            assert!(dir.join("raw").join(format!("{}.eml", sent.id.as_str().replace([':', '/'], "_"))).exists(), "the sent bytes are kept");
            eprintln!("sent {:?}; local Sent copy {}", draft.subject, sent.id.0);

            // delete-after-N-days: age one ledger entry, the next cycle deletes only that one.
            let cp = store.checkpoint(&account.id).unwrap().unwrap();
            let mut parsed = overlook_provider::pop3::Checkpoint::parse(&cp).unwrap();
            let oldest = parsed.entries.keys().next().unwrap().clone();
            parsed.entries.get_mut(&oldest).unwrap().seen_at -= 31 * 86_400_000;
            store.set_checkpoint(&account.id, Some(&parsed.to_json())).unwrap();
            let after_30 = provider(Some(Pop3Policy { delete_after_days: Some(30), ..Default::default() }));
            block_on(run_sync(store.clone(), after_30, None, account.clone(), false));
            let rows = store.pop3_seen(&account.id).unwrap();
            assert_eq!(rows.iter().filter(|r| r.deleted_on_server).map(|r| r.uidl.clone()).collect::<Vec<_>>(), vec![oldest.clone()]);
            assert_eq!(store.message_count(&account.id).unwrap(), count + 1, "deleting on the server removes nothing locally");
            eprintln!("delete after 30 days: {oldest} deleted on the server, the rest kept");

            // leave-on-server off: everything downloaded leaves the server.
            let delete = provider(Some(Pop3Policy { leave_on_server: false, ..Default::default() }));
            block_on(run_sync(store.clone(), delete.clone(), None, account.clone(), false));
            let rows = store.pop3_seen(&account.id).unwrap();
            assert!(rows.iter().all(|r| r.deleted_on_server), "{rows:?}");
            let outcome = block_on(run_sync(store.clone(), delete, None, account.clone(), false));
            assert_eq!((outcome.state, outcome.downloaded), (Some(SyncState::UpToDate), 0));
            assert_eq!(store.message_count(&account.id).unwrap(), count + 1);
            eprintln!("leave on server off: the spike INBOX is empty, {} messages still local", count + 1);

            // Backup opens on a clean directory and serves message sources from its own raw/.
            let target = dir.join("backup");
            let files = crate::backup::write_backup(&store, &dir, &target).unwrap();
            let restored = Store::open(&target.join("overlook.sqlite")).unwrap();
            assert_eq!(restored.message_count(&account.id).unwrap(), count + 1);
            let restored_provider = Pop3Provider::new(servers(None), "secret", target.join("raw"));
            let m = restored.messages_for_account(&account.id).unwrap().into_iter().find(|m| !m.is_outgoing).unwrap();
            let raw = block_on(restored_provider.fetch_raw(&account, &m)).unwrap();
            assert!(String::from_utf8_lossy(&raw).contains("Message-ID:"));
            eprintln!("backup: {files} files at {}; reopened with {} messages", target.display(), count + 1);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn pop3_user_labels_survive_a_full_resync_and_backup_opens_on_a_clean_dir() {
            let env = pop_env("pop3-labels-backup");
            let store = pop_store(&env);
            let provider = pop_provider(&env, None);
            block_on(run_sync(store.clone(), provider.clone(), None, env.account.clone(), false));
            let user = Label { id: LabelId::from("pop3:jason@example.com:user:projects"), account_id: env.account.id.clone(), kind: LabelKind::User, name: "Projects".into(), provider_id: None, color: Some("plum".into()), sort_order: 10 };
            store.upsert_label(&user).unwrap();
            // A lost checkpoint forces a full snapshot: the local label stays, nothing doubles.
            store.set_checkpoint(&env.account.id, Some("not a pop3 checkpoint")).unwrap();
            let outcome = block_on(run_sync(store.clone(), pop_provider(&env, None), None, env.account.clone(), false));
            assert_eq!(outcome.state, Some(SyncState::UpToDate), "{outcome:?}");
            assert_eq!(store.message_count(&env.account.id).unwrap(), 3);
            assert!(store.labels(&env.account.id).unwrap().iter().any(|l| l.id == user.id));
            assert_eq!(env.pop3.lock().commands("RETR"), 3, "messages already on disk are not fetched again");

            let target = env.dir.join("backup");
            let files = crate::backup::write_backup(&store, &env.dir, &target).unwrap();
            assert_eq!(files, 1 + 3, "the database and three .eml files");
            let restored = Store::open(&target.join("overlook.sqlite")).unwrap();
            assert_eq!(restored.message_count(&env.account.id).unwrap(), 3);
            assert_eq!(restored.pop3_seen(&env.account.id).unwrap().len(), 3);
            let message = restored.messages_for_account(&env.account.id).unwrap().remove(0);
            let restored_provider = Pop3Provider::new(pop_servers(&env, None), "hunter2", target.join("raw"));
            let raw = block_on(restored_provider.fetch_raw(&env.account, &message)).unwrap();
            assert!(String::from_utf8_lossy(&raw).contains(&format!("Subject: {}", message.subject)), "the restored copy serves message sources from its own raw/");
        }
    }

    // ---------------------------------------------------------------- Gmail-shaped catch-up

    /// A provider shaped like Gmail: deterministic ids, headers cheaper than full messages,
    /// and a quota that refuses once `allowance` units are spent (20 per header, 60 per
    /// full message, as Google charges).
    #[derive(Default)]
    struct Metered {
        mailbox: Mutex<HashMap<String, Message>>,
        changes: Mutex<Option<RemoteChanges>>,
        allowance: Mutex<usize>,
        headers: Mutex<Vec<String>>,
        bodies: Mutex<Vec<String>>,
    }

    impl Metered {
        fn spend(&self, units: usize) -> Result<(), ProviderError> {
            let mut left = self.allowance.lock().unwrap();
            if *left < units {
                *left = 0;
                return Err(ProviderError::RateLimited("Quota exceeded for quota metric 'Units per minute per user'".into()));
            }
            *left -= units;
            Ok(())
        }
    }

    impl MailProvider for Metered {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Gmail
        }
        fn has_cheap_headers(&self) -> bool {
            true
        }
        fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn fetch_snapshot(&self, _account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
            Box::pin(async { Err(ProviderError::Rejected("not in this test".into())) })
        }
        fn fetch_changes(&self, _account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
            let changes = self.changes.lock().unwrap().take().unwrap_or_else(|| RemoteChanges { checkpoint: Some(checkpoint.to_owned()), ..Default::default() });
            Box::pin(async move { Ok(changes) })
        }
        fn fetch_headers(&self, _account: &Account, ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
            let result = self.spend(20 * ids.len()).map(|()| {
                self.headers.lock().unwrap().extend(ids.iter().map(|p| p.0.clone()));
                let mailbox = self.mailbox.lock().unwrap();
                ids.iter().filter_map(|p| mailbox.get(&p.0)).map(|m| Message { body: Body::default(), ..m.clone() }).collect()
            });
            Box::pin(async move { result })
        }
        fn fetch_messages(&self, _account: &Account, ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
            let result = self.spend(60 * ids.len()).map(|()| {
                self.bodies.lock().unwrap().extend(ids.iter().map(|p| p.0.clone()));
                let mailbox = self.mailbox.lock().unwrap();
                ids.iter().filter_map(|p| mailbox.get(&p.0).cloned()).collect()
            });
            Box::pin(async move { result })
        }
        fn apply(&self, _account: &Account, _op: &PendingOperation, _messages: &[Message], _labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
            Box::pin(async { Ok(AppliedChanges::default()) })
        }
        fn send(&self, _account: &Account, _draft: &Draft, _context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
            Box::pin(async { Err(ProviderError::Rejected("not in this test".into())) })
        }
        fn reconcile_send(&self, _account: &Account, _draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
            Box::pin(async { Ok(SendOutcome::NotDelivered) })
        }
    }

    fn gmail_account() -> Account {
        Account { id: AccountId::from("gmail:j"), provider: ProviderKind::Gmail, display_name: "Jason".into(), email: "jason@example.com".into(), created_at: 0 }
    }

    fn gmail_label(kind: LabelKind, name: &str) -> Label {
        Label { id: LabelId(format!("gmail:j:{name}")), account_id: AccountId::from("gmail:j"), kind, name: name.into(), provider_id: Some(ProviderId(name.into())), color: None, sort_order: 0 }
    }

    /// A Gmail message with a hexadecimal id (newer ids are larger), in the Inbox or not.
    fn gmail_message(n: u32, inbox: bool) -> Message {
        let gid = format!("{n:016x}");
        let mut m = raw_message(&gid, "INBOX", &format!("<{gid}@example>"), None, &[], i64::from(n) * 1000, true);
        m.id = MessageId(format!("gmail:j:{gid}"));
        m.account_id = AccountId::from("gmail:j");
        m.conversation_id = ConversationId(format!("gmail:j:{gid}"));
        m.provider_id = Some(ProviderId(gid));
        m.label_ids = if inbox { [LabelId("gmail:j:INBOX".into())].into_iter().collect() } else { BTreeSet::new() };
        m
    }

    fn gmail_store(stored: &[Message]) -> (Arc<Store>, Account) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let account = gmail_account();
        store.upsert_account(&account).unwrap();
        // As with real Gmail, the star is a flag, not a stored label.
        store.upsert_label(&gmail_label(LabelKind::Inbox, "INBOX")).unwrap();
        store.upsert_messages(stored).unwrap();
        store.set_checkpoint(&account.id, Some("history-1")).unwrap();
        // The first download happened long ago, with today's coverage.
        store.set_setting(&coverage_key(&account.id), &COVERAGE_VERSION).unwrap();
        (store, account)
    }

    fn pid(m: &Message) -> ProviderId {
        m.provider_id.clone().unwrap()
    }

    #[test]
    fn a_long_catch_up_lists_new_mail_first_and_resumes_after_a_quota_stop() {
        let kept = gmail_message(1, true);
        let refreshed = gmail_message(2, true);
        let gone = gmail_message(3, true);
        let (store, account) = gmail_store(&[kept.clone(), refreshed.clone(), gone.clone()]);
        let provider = Arc::new(Metered::default());
        // 200 new messages arrived while Overlook was closed. Of the older messages not
        // stored here, one was moved back to the Inbox, one archived elsewhere, and one
        // starred where it lies in the archive.
        let new: Vec<Message> = (100..300).map(|n| gmail_message(n, true)).collect();
        let back_in_inbox = gmail_message(50, true);
        let archived_elsewhere = gmail_message(51, false);
        let starred_elsewhere = gmail_message(52, false);
        {
            let mut mailbox = provider.mailbox.lock().unwrap();
            for m in new.iter().chain([&back_in_inbox, &archived_elsewhere, &starred_elsewhere, &refreshed]) {
                mailbox.insert(pid(m).0, m.clone());
            }
        }
        let read_and_starred = overlook_provider::LabelState {
            label_ids: [LabelId("gmail:j:INBOX".into())].into_iter().collect(),
            is_read: true,
            is_starred: true,
            ..Default::default()
        };
        *provider.changes.lock().unwrap() = Some(RemoteChanges {
            checkpoint: Some("history-2".into()),
            deleted: vec![gone.id.clone()],
            to_download: new.iter().rev().map(pid).collect(),
            relabeled: vec![
                overlook_provider::Relabel { provider_id: pid(&kept), state: Some(read_and_starred) },
                overlook_provider::Relabel { provider_id: pid(&refreshed), state: None },
                overlook_provider::Relabel { provider_id: pid(&back_in_inbox), state: Some(overlook_provider::LabelState { label_ids: back_in_inbox.label_ids.clone(), ..Default::default() }) },
                overlook_provider::Relabel { provider_id: pid(&archived_elsewhere), state: Some(Default::default()) },
                overlook_provider::Relabel { provider_id: pid(&starred_elsewhere), state: Some(overlook_provider::LabelState { is_starred: true, ..Default::default() }) },
            ],
            ..Default::default()
        });
        // Enough quota for about half the headers before Google refuses.
        *provider.allowance.lock().unwrap() = 2_000;
        let dyn_provider: Arc<dyn MailProvider> = provider.clone();

        let first = block_on(run_sync(store.clone(), dyn_provider.clone(), None, account.clone(), false));
        assert!(first.rate_limited, "the quota stop is reported");
        assert_eq!(store.checkpoint(&account.id).unwrap().as_deref(), Some("history-2"), "the history position moved past what was read");
        let kept_now = store.message(&kept.id).unwrap().unwrap();
        assert!(kept_now.is_read && kept_now.is_starred && kept_now.body.is_cached(), "a label change applies without a download");
        assert!(store.message(&gone.id).unwrap().is_none(), "a deletion applies");
        let listed = provider.headers.lock().unwrap().clone();
        assert!(!listed.is_empty() && listed.len() < 200, "some headers listed before the stop: {}", listed.len());
        assert_eq!(listed[0], pid(&refreshed).0, "a label refresh of a stored message comes first");
        assert_eq!(listed[1], pid(&new[199]).0, "then new mail, newest first");
        let newest = store.message(&new[199].id).unwrap().expect("listed by its headers");
        assert!(!newest.body.is_cached(), "listed before its body");
        assert!(provider.bodies.lock().unwrap().is_empty(), "no full download before the headers are in");

        // The minute passes; the next sync carries on where the first stopped.
        *provider.allowance.lock().unwrap() = 1_000_000;
        let second = block_on(run_sync(store.clone(), dyn_provider.clone(), None, account.clone(), false));
        assert!(!second.rate_limited && !second.more_to_download);
        let headers = provider.headers.lock().unwrap().clone();
        let unique: BTreeSet<&String> = headers.iter().collect();
        assert_eq!(unique.len(), headers.len(), "no header is fetched twice");
        let bodies = provider.bodies.lock().unwrap().clone();
        let unique: BTreeSet<&String> = bodies.iter().collect();
        assert_eq!(unique.len(), bodies.len(), "no body is fetched twice");
        assert_eq!(bodies.len(), 202, "the 200 new messages, the one back in the Inbox and the starred one");
        assert!(!bodies.contains(&pid(&kept).0), "a relabeled stored message isn't downloaded again");
        for m in new.iter().chain([&back_in_inbox, &starred_elsewhere]) {
            assert!(store.message(&m.id).unwrap().is_some_and(|m| m.body.is_cached()), "{} downloaded", m.id);
        }
        assert!(store.message(&archived_elsewhere.id).unwrap().is_none(), "an old message archived elsewhere isn't fetched");
        assert!(queued_downloads(&store, &account.id) == 0);
        assert_eq!(store.account_status(&account.id).unwrap().state, SyncState::UpToDate);
    }

    #[test]
    fn a_few_new_messages_download_in_full_straight_away() {
        let (store, account) = gmail_store(&[]);
        let provider = Arc::new(Metered::default());
        let new: Vec<Message> = (10..15).map(|n| gmail_message(n, true)).collect();
        provider.mailbox.lock().unwrap().extend(new.iter().map(|m| (pid(m).0, m.clone())));
        store.upsert_messages(&[gmail_message(1, true)]).unwrap();
        *provider.changes.lock().unwrap() = Some(RemoteChanges { checkpoint: Some("history-2".into()), to_download: new.iter().map(pid).collect(), ..Default::default() });
        *provider.allowance.lock().unwrap() = 1_000_000;
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert!(provider.headers.lock().unwrap().is_empty(), "headers first only pays off for many");
        assert_eq!(provider.bodies.lock().unwrap().len(), 5);
    }

    #[test]
    fn a_catch_up_keeps_the_newest_messages_up_to_the_limit() {
        let (store, account) = gmail_store(&[gmail_message(1, true)]);
        let provider = Arc::new(Metered::default());
        let ids: Vec<ProviderId> = (0..(CATCH_UP_LIMIT as u32 + 50)).rev().map(|n| ProviderId(format!("{:016x}", n + 10))).collect();
        queue_downloads(&store, provider.as_ref(), &account.id, ids.clone(), Some(CATCH_UP_LIMIT));
        let queued = backlog(&store, &account.id);
        assert_eq!(queued.len(), CATCH_UP_LIMIT);
        assert_eq!(queued[0], ids[0], "the newest stay");
        assert_eq!(queue(&store, &headers_key(&account.id)).len(), CATCH_UP_LIMIT, "listed by their headers first");
    }

    #[test]
    fn a_used_up_slice_hands_back_without_downloading() {
        let (store, account) = gmail_store(&[gmail_message(1, true)]);
        let provider = Metered::default();
        *provider.allowance.lock().unwrap() = 1_000_000;
        save_backlog(&store, &account.id, &[ProviderId(format!("{:016x}", 9))]);
        let mut outcome = SyncOutcome::default();
        block_on(drain_backlog(&store, &provider, &account, &mut outcome, Instant::now())).unwrap();
        assert!(outcome.more_to_download, "the next sync carries on");
        assert!(provider.bodies.lock().unwrap().is_empty());
        assert_eq!(backlog(&store, &account.id).len(), 1, "nothing lost");
    }

    #[test]
    fn re_downloads_left_in_the_old_backlog_survive_the_upgrade() {
        let refreshing = gmail_message(7, true);
        let missing = gmail_message(8, true);
        let (store, account) = gmail_store(&[refreshing.clone()]);
        // An interrupted refresh under the old scheme: a stored message waits in the backlog
        // to be downloaded again, beside one not downloaded yet.
        save_backlog(&store, &account.id, &[pid(&refreshing), pid(&missing)]);
        split_redownloads(&store, &account.id);
        assert_eq!(backlog(&store, &account.id), vec![pid(&missing)]);
        assert_eq!(queue(&store, &redownload_key(&account.id)), vec![pid(&refreshing)]);
        // Once only: later backlog entries are left alone.
        save_backlog(&store, &account.id, &[pid(&refreshing)]);
        split_redownloads(&store, &account.id);
        assert_eq!(backlog(&store, &account.id), vec![pid(&refreshing)]);
    }

    #[test]
    fn a_body_downloaded_meanwhile_isnt_fetched_again_but_a_redownload_is() {
        let opened = gmail_message(7, true);
        let waiting = gmail_message(8, true);
        let (store, account) = gmail_store(&[opened.clone(), Message { body: Body::default(), ..waiting.clone() }]);
        let provider = Metered::default();
        provider.mailbox.lock().unwrap().extend([opened.clone(), waiting.clone()].map(|m| (pid(&m).0, m)));
        *provider.allowance.lock().unwrap() = 1_000_000;
        // Both were queued for their bodies; the first was opened and downloaded meanwhile.
        save_backlog(&store, &account.id, &[pid(&opened), pid(&waiting)]);
        // A one-time re-parse asks for the opened one again on purpose.
        enqueue(&store, &account.id, vec![pid(&opened)], false);
        let mut outcome = SyncOutcome::default();
        block_on(drain_backlog(&store, &provider, &account, &mut outcome, Instant::now() + Duration::from_secs(5))).unwrap();
        assert_eq!(*provider.bodies.lock().unwrap(), vec![pid(&waiting).0, pid(&opened).0], "the backlog skips the opened message; the re-download fetches it");
        assert_eq!(queued_downloads(&store, &account.id), 0);
    }

    #[test]
    fn empty_account_with_checkpoint_runs_incremental_sync_instead_of_download_full() {
        struct EmptyInboxProvider {
            snapshots: Mutex<usize>,
            fetches: Mutex<usize>,
        }
        impl MailProvider for EmptyInboxProvider {
            fn kind(&self) -> ProviderKind { ProviderKind::Gmail }
            fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> { Box::pin(async { Ok(()) }) }
            fn fetch_snapshot(&self, _account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
                *self.snapshots.lock().unwrap() += 1;
                Box::pin(async { Ok(MailboxSnapshot { checkpoint: Some("cp-full".into()), ..Default::default() }) })
            }
            fn fetch_changes(&self, _account: &Account, _checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
                *self.fetches.lock().unwrap() += 1;
                Box::pin(async { Ok(RemoteChanges { checkpoint: Some("cp-2".into()), ..Default::default() }) })
            }
            fn fetch_messages(&self, _account: &Account, _ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply(&self, _account: &Account, _op: &PendingOperation, _messages: &[Message], _labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
                Box::pin(async { Ok(AppliedChanges::default()) })
            }
            fn send(&self, _account: &Account, _draft: &Draft, _context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
                Box::pin(async { Err(ProviderError::Rejected("unused".into())) })
            }
            fn reconcile_send(&self, _account: &Account, _draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
                Box::pin(async { Ok(SendOutcome::NotDelivered) })
            }
        }

        let (store, account) = gmail_store(&[]);
        assert_eq!(store.message_count(&account.id).unwrap(), 0);
        let provider = Arc::new(EmptyInboxProvider { snapshots: Mutex::new(0), fetches: Mutex::new(0) });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert_eq!(*provider.snapshots.lock().unwrap(), 0, "must not re-run download_full when checkpoint exists");
        assert_eq!(*provider.fetches.lock().unwrap(), 1);
        assert_eq!(store.checkpoint(&account.id).unwrap().as_deref(), Some("cp-2"));
    }

    #[test]
    fn rejected_mail_op_marks_only_that_op_failed_and_continues_queue() {
        struct RejectFirstProvider {
            calls: Mutex<usize>,
        }
        impl MailProvider for RejectFirstProvider {
            fn kind(&self) -> ProviderKind { ProviderKind::Imap }
            fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> { Box::pin(async { Ok(()) }) }
            fn fetch_snapshot(&self, _account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
                Box::pin(async { Ok(MailboxSnapshot::default()) })
            }
            fn fetch_changes(&self, _account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
                let cp = checkpoint.to_owned();
                Box::pin(async move { Ok(RemoteChanges { checkpoint: Some(cp), ..Default::default() }) })
            }
            fn fetch_messages(&self, _account: &Account, _ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply(&self, _account: &Account, _op: &PendingOperation, _messages: &[Message], _labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                let n = *calls;
                Box::pin(async move {
                    if n == 1 {
                        Err(ProviderError::Rejected("message missing".into()))
                    } else {
                        Ok(AppliedChanges::default())
                    }
                })
            }
            fn send(&self, _account: &Account, _draft: &Draft, _context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
                Box::pin(async { Err(ProviderError::Rejected("unused".into())) })
            }
            fn reconcile_send(&self, _account: &Account, _draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
                Box::pin(async { Ok(SendOutcome::NotDelivered) })
            }
        }

        let (store, account, _) = seeded();
        let msgs = store.messages_for_account(&account.id).unwrap();
        let first_id = msgs[0].id.clone();
        let second_id = msgs[1].id.clone();
        store.apply_change(&account.id, overlook_store::LocalChange::SetStarred { message_ids: vec![first_id], starred: true }).unwrap();
        store.apply_change(&account.id, overlook_store::LocalChange::SetRead { message_ids: vec![second_id], read: false }).unwrap();

        let provider = Arc::new(RejectFirstProvider { calls: Mutex::new(0) });
        let outcome = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(outcome.state, Some(SyncState::UpToDate));
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.applied, 1);
        let remaining = store.pending_operations(&account.id).unwrap();
        assert_eq!(remaining.iter().filter(|op| op.state == OperationState::Pending).count(), 0, "second op was replayed instead of stalling behind the rejected one");
        assert_eq!(remaining.iter().filter(|op| op.state == OperationState::Failed).count(), 1);
    }

    #[test]
    fn sync_calendar_clears_syncing_state_when_projection_changes_mid_sync() {
        struct ProjectionFlipCalendar {
            store: Arc<Store>,
            account: AccountId,
        }
        impl CalendarProvider for ProjectionFlipCalendar {
            fn has_calendar_access(&self) -> bool { true }
            fn list_calendars(&self, account: &Account) -> BoxFuture<'_, Result<Vec<Calendar>, ProviderError>> {
                let cal = Calendar {
                    id: CalendarId(format!("{}:cal:primary", account.id.0)),
                    account_id: account.id.clone(),
                    provider_id: Some(ProviderId("primary".into())),
                    name: "Primary".into(),
                    color: None,
                    is_primary: true,
                    can_edit: true,
                    visible: true,
                    sort_order: 0,
                    default_reminders: vec![],
                };
                Box::pin(async move { Ok(vec![cal]) })
            }
            fn fetch_events(&self, _account: &Account, _calendar: &Calendar, _sync_token: Option<&str>) -> BoxFuture<'_, Result<overlook_provider::EventChanges, ProviderError>> {
                // Simulate a concurrent timezone change in the store so apply_calendar_download returns Ok(false).
                let target = if overlook_core::tz::current_definition() == overlook_core::tz::ZoneDefinition::Named("Asia/Tokyo".into()) {
                    "America/New_York"
                } else {
                    "Asia/Tokyo"
                };
                let next = overlook_core::tz::ZoneDefinition::Named(target.into());
                let _ = self.store.project_calendar_time_zone(&overlook_core::tz::current_zone(), &next);
                let _ = &self.account;
                Box::pin(async { Ok(overlook_provider::EventChanges::default()) })
            }
            fn respond(&self, _account: &Account, _calendar: &Calendar, _event: &Event, _response: ResponseStatus) -> BoxFuture<'_, Result<(), ProviderError>> {
                Box::pin(async { Ok(()) })
            }
            fn create_event(&self, _account: &Account, _calendar: &Calendar, _event: &Event) -> BoxFuture<'_, Result<Event, ProviderError>> {
                Box::pin(async { Err(ProviderError::Rejected("unused".into())) })
            }
            fn update_event(&self, _account: &Account, _calendar: &Calendar, _event: &Event) -> BoxFuture<'_, Result<Event, ProviderError>> {
                Box::pin(async { Err(ProviderError::Rejected("unused".into())) })
            }
            fn delete_event(&self, _account: &Account, _calendar: &Calendar, _provider_id: &ProviderId) -> BoxFuture<'_, Result<(), ProviderError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let (store, account) = gmail_store(&[]);
        set_calendar_status(&store, &account.id, &SyncState::UpToDate);
        let cal = ProjectionFlipCalendar { store: store.clone(), account: account.id.clone() };
        let mut outcome = SyncOutcome::default();
        block_on(sync_calendar(&store, &cal, &account, &mut outcome));
        assert_ne!(calendar_status(&store, &account.id), SyncState::Syncing);
        assert_eq!(calendar_status(&store, &account.id), SyncState::UpToDate);
    }

    #[test]
    fn reconcile_send_delivered_preserves_prefixed_id_conversation_and_threading() {
        struct ReconcileDeliveredGmail;
        impl MailProvider for ReconcileDeliveredGmail {
            fn kind(&self) -> ProviderKind { ProviderKind::Gmail }
            fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> { Box::pin(async { Ok(()) }) }
            fn fetch_snapshot(&self, _account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
                Box::pin(async { Ok(MailboxSnapshot::default()) })
            }
            fn fetch_changes(&self, _account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
                let cp = checkpoint.to_owned();
                Box::pin(async move { Ok(RemoteChanges { checkpoint: Some(cp), ..Default::default() }) })
            }
            fn fetch_messages(&self, _account: &Account, _ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn apply(&self, _account: &Account, _op: &PendingOperation, _messages: &[Message], _labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
                Box::pin(async { Ok(AppliedChanges::default()) })
            }
            fn send(&self, _account: &Account, _draft: &Draft, _context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
                Box::pin(async { Err(ProviderError::Uncertain) })
            }
            fn reconcile_send(&self, _account: &Account, _draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
                Box::pin(async { Ok(SendOutcome::Delivered(ProviderId("gmail-sent-42".into()))) })
            }
        }

        let mut parent = gmail_message(10, true);
        parent.conversation_id = ConversationId("gmail:j:thread-42".into());
        parent.rfc_message_id = Some("<m2@northstar.example>".into());
        parent.references = vec!["<m1@northstar.example>".into()];
        let (store, account) = gmail_store(&[parent.clone()]);

        let mut draft = Draft::new(account.id.clone(), DraftKind::Reply, now());
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Re: Thread".into();
        draft.body_text = "Reply body".into();
        draft.in_reply_to = Some(parent.id.clone());
        store.save_draft(&draft).unwrap();
        let op = store.queue_send(&draft).unwrap();

        let provider = Arc::new(ReconcileDeliveredGmail);
        let first = block_on(run_sync(store.clone(), provider.clone(), None, account.clone(), false));
        assert_eq!(first.uncertain, vec!["Re: Thread".to_owned()]);
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        let _ = store.set_operation_state(&op.id, OperationState::Uncertain, Some("uncertain"));

        let second = block_on(run_sync(store.clone(), provider, None, account.clone(), false));
        assert_eq!(second.sent, vec!["Re: Thread".to_owned()]);
        let sent = store.message(&MessageId::from("gmail:j:gmail-sent-42")).unwrap().expect("prefixed message id stored");
        assert_eq!(sent.conversation_id, ConversationId("gmail:j:thread-42".into()));
        assert_eq!(sent.in_reply_to.as_deref(), Some("<m2@northstar.example>"));
        assert_eq!(sent.references, vec!["<m1@northstar.example>", "<m2@northstar.example>"]);
    }
}
