//! Durable local storage.
//!
//! One SQLite database per profile holds every account. The interface reads from here
//! immediately, online or offline. Each local mailbox change is written together with its
//! pending operation in a single transaction; callers may only report "Saved on this
//! device" after the call returns `Ok`.
//!
//! Protected data (drafts, Outbox items, outgoing attachments, pending operations) lives in
//! its own tables and is never touched by cache eviction.
//!
//! Downloaded mail is a replaceable cache for Gmail and IMAP accounts, where the server keeps
//! the primary copy. For POP3 accounts the local store *is* the primary copy: nothing may
//! evict their messages. Any eviction routine must check [`Store::is_local_primary`] first.

mod mcp_mail_read;
mod mcp_write;
mod index;
mod calendar_connections;
mod calendar_subscriptions;
mod contact_cards;
mod caldav;
mod caldav_outbox;
mod schema;
mod draft_sync;
mod snooze;
mod time_zone;
mod history;
pub use history::{reversal_for, HistoryEntry, Reversal, HISTORY_MAX_ENTRIES};
pub use draft_sync::{DraftEditGuard, DraftSyncEntry, DraftUpload, same_draft_content};

pub use index::{apply_to_message, MailIndex};
pub use mcp_mail_read::McpMailSelection;
pub use mcp_write::{McpCalDavResolution, McpCalendar, McpWriteKey, McpWriteOutcome, McpWriteTxn};

use overlook_core::focus::{FocusRule, FocusTab};
use overlook_core::sanitize::html_to_text;
use overlook_core::time::{now, Timestamp};
use overlook_core::*;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    /// Object-level authorization failed: the record belongs to another account.
    #[error("that {0} belongs to a different account")]
    NotOwned(&'static str),
}

/// Tables whose rows carry an `account_id`, for object-level authorization. The table name
/// comes from this fixed list, never from input.
#[derive(Clone, Copy, Debug)]
enum Owned {
    Message,
    Label,
    Draft,
    Calendar,
    Event,
}

impl Owned {
    fn table(self) -> &'static str {
        match self {
            Owned::Message => "messages",
            Owned::Label => "labels",
            Owned::Draft => "drafts",
            Owned::Calendar => "calendars",
            Owned::Event => "events",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Owned::Message => "message",
            Owned::Label => "label",
            Owned::Draft => "draft",
            Owned::Calendar => "calendar",
            Owned::Event => "event",
        }
    }
}

/// Object-level authorization for create, read, update and delete by id: every existing
/// record named must belong to `account`. Ids that do not exist are left to the caller
/// (a create, or a no-op). Unpredictable ids are not relied on.
fn ensure_owned<'a>(tx: &Connection, what: Owned, account: &AccountId, ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let sql = format!("SELECT account_id FROM {} WHERE id=?1", what.table());
    let mut statement = tx.prepare_cached(&sql)?;
    for id in ids {
        let owner: Option<String> = statement.query_row([id], |r| r.get(0)).optional()?;
        if owner.is_some_and(|owner| owner != account.0) {
            tracing::warn!(target: "overlook::access", kind = what.noun(), "refused a change to another account's record");
            return Err(StoreError::NotOwned(what.noun()));
        }
    }
    Ok(())
}

/// Refuses a record whose own `account_id` names a different account than the caller's.
fn ensure_same_account(record_account: &AccountId, account: &AccountId, noun: &'static str) -> Result<()> {
    if record_account != account {
        tracing::warn!(target: "overlook::access", kind = noun, "refused a change to another account's record");
        return Err(StoreError::NotOwned(noun));
    }
    Ok(())
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Which mailbox the list is showing.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MailboxView {
    Kind(LabelKind),
    Label(LabelId),
}

/// Where a message is kept, from [`Store::message_places`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagePlace {
    pub id: MessageId,
    pub provider_id: Option<ProviderId>,
    pub conversation_id: ConversationId,
    pub is_read: bool,
    pub is_starred: bool,
    pub label_ids: Vec<LabelId>,
}

/// Secondary filter tabs above the message list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ListFilter {
    #[default]
    All,
    Unread,
    Attachments,
}

/// A local mailbox change. Each variant maps to one [`OperationKind`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalChange {
    SetRead { message_ids: Vec<MessageId>, read: bool },
    SetStarred { message_ids: Vec<MessageId>, starred: bool },
    AddLabel { message_ids: Vec<MessageId>, label_id: LabelId },
    RemoveLabel { message_ids: Vec<MessageId>, label_id: LabelId },
    Archive { message_ids: Vec<MessageId> },
    Trash { message_ids: Vec<MessageId> },
    Untrash { message_ids: Vec<MessageId> },
    /// Delete for good: the rows are removed now and the server follows. With `folder`
    /// ("Empty Folder") the server empties the whole folder, not only the cached messages.
    DeleteForever { message_ids: Vec<MessageId>, folder: Option<LabelKind> },
}

impl LocalChange {
    pub fn message_ids(&self) -> &[MessageId] {
        match self {
            LocalChange::SetRead { message_ids, .. }
            | LocalChange::SetStarred { message_ids, .. }
            | LocalChange::AddLabel { message_ids, .. }
            | LocalChange::RemoveLabel { message_ids, .. }
            | LocalChange::Archive { message_ids }
            | LocalChange::Trash { message_ids }
            | LocalChange::Untrash { message_ids }
            | LocalChange::DeleteForever { message_ids, .. } => message_ids,
        }
    }

    fn into_operation(self) -> OperationKind {
        match self {
            LocalChange::SetRead { message_ids, read } => OperationKind::SetRead { message_ids, read },
            LocalChange::SetStarred { message_ids, starred } => OperationKind::SetStarred { message_ids, starred },
            LocalChange::AddLabel { message_ids, label_id } => OperationKind::AddLabel { message_ids, label_id },
            LocalChange::RemoveLabel { message_ids, label_id } => OperationKind::RemoveLabel { message_ids, label_id },
            LocalChange::Archive { message_ids } => OperationKind::Archive { message_ids },
            LocalChange::Trash { message_ids } => OperationKind::Trash { message_ids },
            LocalChange::Untrash { message_ids } => OperationKind::Untrash { message_ids },
            LocalChange::DeleteForever { message_ids, folder } => OperationKind::DeleteForever { message_ids, provider_ids: Vec::new(), folder },
        }
    }
}

pub struct Store {
    path: Option<PathBuf>,
    conn: Mutex<Connection>,
    /// A small pool of read-only connections for the reads the window does on every action
    /// (the mail index, the open conversation). With WAL they read the last committed state
    /// concurrently while a sync holds `conn` for a write, so the UI never waits for a
    /// download. `None` in memory.
    readers: Option<Vec<Mutex<Connection>>>,
    next_reader: AtomicUsize,
    editing_drafts: Mutex<HashMap<DraftId, usize>>,
    /// A sync may outlive its window while another controller opens from the same store.
    mail_syncs: Mutex<HashMap<AccountId, Weak<()>>>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                StoreError::Invalid(format!("could not create database directory {}: {e}", parent.display()))
            })?;
        }
        let writer = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut store = Self::init(writer, Some(path.to_path_buf()))?;
        let mut readers = Vec::with_capacity(2);
        for _ in 0..2 {
            let reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            reader.busy_timeout(std::time::Duration::from_secs(5))?;
            reader.pragma_update(None, "foreign_keys", "ON")?;
            reader.pragma_update(None, "cache_size", -16384)?;
            reader.pragma_update(None, "temp_store", "MEMORY")?;
            reader.pragma_update(None, "query_only", "ON")?;
            readers.push(Mutex::new(reader));
        }
        store.readers = Some(readers);
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let user_version = schema::ensure_supported(&conn)?;
        if user_version == 0 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -16384)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "journal_size_limit", 67_108_864i64)?;
        schema::migrate(&mut conn)?;
        Ok(Self {
            path,
            conn: Mutex::new(conn),
            readers: None,
            next_reader: AtomicUsize::new(0),
            editing_drafts: Mutex::new(HashMap::new()),
            mail_syncs: Mutex::new(HashMap::new()),
        })
    }

    /// Claims the account's mail sync until the returned lease is dropped. A new window
    /// must skip replay while a previous controller is still finishing its provider calls.
    pub fn try_mail_sync(&self, account: &AccountId) -> Option<Arc<()>> {
        let mut syncs = self.mail_syncs.lock().expect("mail sync mutex poisoned");
        if syncs.get(account).and_then(Weak::upgrade).is_some() {
            return None;
        }
        let lease = Arc::new(());
        syncs.insert(account.clone(), Arc::downgrade(&lease));
        Some(lease)
    }

    fn with_tx<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        f(&conn)
    }

    /// Runs a read-only closure with mutable access to a reader connection (or the writer in memory).
    fn with_read_mut<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        match &self.readers {
            Some(readers) => {
                for r in readers {
                    if let Ok(mut guard) = r.try_lock() {
                        return f(&mut guard);
                    }
                }
                let idx = self.next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
                let mut guard = readers[idx].lock().expect("store reader mutex poisoned");
                f(&mut guard)
            }
            None => {
                let mut conn = self.conn.lock().expect("store mutex poisoned");
                f(&mut conn)
            }
        }
    }

    /// Runs a read-only query on a reader connection when there is one.
    fn with_read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.with_read_mut(|c| f(c))
    }

    /// Runs multi-statement reads inside a single deferred read transaction so every query
    /// sees a consistent WAL snapshot.
    fn with_read_tx<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        self.with_read_mut(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    // ----------------------------------------------------------------- accounts

    pub fn upsert_account(&self, account: &Account) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO accounts(id, provider, display_name, email, created_at) VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(id) DO UPDATE SET provider=excluded.provider, display_name=excluded.display_name, email=excluded.email",
                params![account.id.0, account.provider.as_key(), account.display_name, account.email, account.created_at],
            )?;
            Ok(())
        })
    }

    /// The user's mail accounts, oldest first. The offline-folders account is not one of
    /// them: see [`Store::offline_account`].
    pub fn accounts(&self) -> Result<Vec<Account>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT id, provider, display_name, email, created_at FROM accounts WHERE provider != 'local' ORDER BY created_at")?;
            let rows = stmt.query_map([], |r| {
                Ok(Account {
                    id: AccountId(r.get(0)?),
                    provider: ProviderKind::from_key(&r.get::<_, String>(1)?).unwrap_or(ProviderKind::Sample),
                    display_name: r.get(2)?,
                    email: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// The account that holds offline folders, created the first time it is asked for.
    pub fn offline_account(&self) -> Result<Account> {
        let account = Account::offline();
        let exists: bool = self.with_read(|c| Ok(c.query_row("SELECT 1 FROM accounts WHERE id=?1", [&account.id.0], |_| Ok(())).optional()?.is_some()))?;
        if !exists {
            self.with_conn(|c| {
                c.execute(
                    "INSERT OR IGNORE INTO accounts(id, provider, display_name, email, created_at) VALUES(?1,?2,?3,?4,?5)",
                    params![account.id.0, account.provider.as_key(), account.display_name, account.email, now()],
                )?;
                Ok(())
            })?;
        }
        Ok(account)
    }

    /// Every message id of an account, for housekeeping of files kept beside the rows.
    pub fn message_ids_of(&self, account: &AccountId) -> Result<HashSet<MessageId>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT id FROM messages WHERE account_id=?1")?;
            let rows = stmt.query_map([&account.0], |r| Ok(MessageId(r.get(0)?)))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Where each message of an account is kept and what Overlook knows about it beyond
    /// its bytes: for offline folders, which file, folder and state to keep in step.
    pub fn message_places(&self, account: &AccountId) -> Result<Vec<MessagePlace>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT m.id, m.provider_id, m.conversation_id, m.is_read, m.is_starred,
                        (SELECT group_concat(label_id, char(31)) FROM message_labels WHERE message_id=m.id)
                 FROM messages m WHERE m.account_id=?1",
            )?;
            let rows = stmt.query_map([&account.0], |r| {
                let labels: Option<String> = r.get(5)?;
                Ok(MessagePlace {
                    id: MessageId(r.get(0)?),
                    provider_id: r.get::<_, Option<String>>(1)?.map(ProviderId),
                    conversation_id: ConversationId(r.get(2)?),
                    is_read: r.get(3)?,
                    is_starred: r.get(4)?,
                    label_ids: labels.map(|l| l.split('\u{1f}').map(LabelId::from).collect()).unwrap_or_default(),
                })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Records where messages are kept (offline folders: each message's file).
    pub fn set_provider_ids(&self, ids: &[(MessageId, Option<ProviderId>)]) -> Result<()> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached("UPDATE messages SET provider_id=?2 WHERE id=?1")?;
            for (id, pid) in ids {
                stmt.execute(params![id.0, pid.as_ref().map(|p| &p.0)])?;
            }
            Ok(())
        })
    }

    pub fn account_by_email(&self, provider: ProviderKind, email: &str) -> Result<Option<Account>> {
        Ok(self
            .accounts()?
            .into_iter()
            .find(|a| a.provider == provider && a.email.eq_ignore_ascii_case(email)))
    }

    /// Removes an account and everything that belongs to it (cascade).
    pub fn delete_account(&self, account: &AccountId) -> Result<()> {
        self.with_tx(|tx| {
            // Delete messages explicitly first so AFTER DELETE triggers clean up messages_fts
            // (SQLite ON DELETE CASCADE does not fire triggers on child tables).
            tx.execute("DELETE FROM messages WHERE account_id=?1", [&account.0])?;
            tx.execute("DELETE FROM accounts WHERE id=?1", [&account.0])?;
            Ok(())
        })
    }

    // ------------------------------------------------------------------- labels

    /// Replaces the account's label list with the provider's current list. Labels that no
    /// longer exist are removed (and detached from messages by cascade).
    pub fn replace_labels(&self, account: &AccountId, labels: &[Label]) -> Result<()> {
        self.with_tx(|tx| {
            for label in labels {
                tx.execute(
                    "INSERT INTO labels(id, account_id, kind, name, provider_id, color, sort_order) VALUES(?1,?2,?3,?4,?5,?6,?7)
                     ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, name=excluded.name, provider_id=excluded.provider_id, color=excluded.color, sort_order=excluded.sort_order",
                    params![label.id.0, label.account_id.0, label.kind.as_key(), label.name, label.provider_id.as_ref().map(|p| &p.0), label.color, label.sort_order],
                )?;
            }
            let keep: Vec<String> = labels.iter().map(|l| l.id.0.clone()).collect();
            let mut stmt = tx.prepare("SELECT id FROM labels WHERE account_id=?1")?;
            let existing: Vec<String> = stmt.query_map([&account.0], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            for id in existing.into_iter().filter(|id| !keep.contains(id)) {
                tx.execute("DELETE FROM labels WHERE id=?1", [&id])?;
            }
            Ok(())
        })
    }

    /// Records a folder renamed at the provider. When the id changed (an IMAP path) the new
    /// row takes over the old one's messages, so the folder keeps its mail until the next
    /// sync lists it again.
    pub fn rename_label(&self, account: &AccountId, old: &LabelId, renamed: &Label) -> Result<()> {
        self.rename_folders(account, &[(old.clone(), renamed.clone())], &[])
    }

    /// Records several folders renamed together (a folder and the ones inside it), each like
    /// [`Store::rename_label`], in one transaction. `id_prefixes` lists `(old, new)` starts
    /// of provider ids that name a message by its folder (IMAP); stored messages and queued
    /// permanent deletions are rewritten to the new start, so the next sync still knows them.
    pub fn rename_folders(&self, account: &AccountId, renames: &[(LabelId, Label)], id_prefixes: &[(String, String)]) -> Result<()> {
        if renames.iter().any(|(_, renamed)| &renamed.account_id != account) {
            return Err(StoreError::Invalid("the label belongs to another account".into()));
        }
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Label, account, renames.iter().map(|(old, _)| old.0.as_str()))?;
            for (old, renamed) in renames {
                tx.execute(
                    "INSERT INTO labels(id, account_id, kind, name, provider_id, color, sort_order) VALUES(?1,?2,?3,?4,?5,?6,?7)
                     ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, name=excluded.name, provider_id=excluded.provider_id, color=excluded.color, sort_order=excluded.sort_order",
                    params![renamed.id.0, renamed.account_id.0, renamed.kind.as_key(), renamed.name, renamed.provider_id.as_ref().map(|p| &p.0), renamed.color, renamed.sort_order],
                )?;
                if &renamed.id != old {
                    tx.execute("UPDATE OR IGNORE message_labels SET label_id=?2 WHERE label_id=?1", params![old.0, renamed.id.0])?;
                    tx.execute("DELETE FROM labels WHERE id=?1", [&old.0])?;
                }
            }
            let id_changes: Vec<(&LabelId, &LabelId)> = renames.iter().filter(|(old, renamed)| old != &renamed.id).map(|(old, renamed)| (old, &renamed.id)).collect();
            if id_prefixes.is_empty() && id_changes.is_empty() {
                return Ok(());
            }
            // Undo history names folders by id as well.
            history::rename_labels_tx(tx, account, &id_changes)?;
            for (old, new) in id_prefixes {
                if old.is_empty() {
                    tx.prepare_cached(
                        "UPDATE messages SET provider_id = ?2 || provider_id WHERE account_id=?1 AND provider_id IS NOT NULL",
                    )?
                    .execute(params![account.0, new])?;
                } else if let Some(upper) = prefix_upper_bound(old) {
                    tx.prepare_cached(
                        "UPDATE messages SET provider_id = ?3 || substr(provider_id, length(?2) + 1)
                         WHERE account_id=?1 AND provider_id >= ?2 AND provider_id < ?4",
                    )?
                    .execute(params![account.0, old, new, upper])?;
                } else {
                    tx.prepare_cached(
                        "UPDATE messages SET provider_id = ?3 || substr(provider_id, length(?2) + 1)
                         WHERE account_id=?1 AND provider_id >= ?2",
                    )?
                    .execute(params![account.0, old, new])?;
                }
            }
            // Queued operations name the folder too: a permanent deletion by its messages'
            // provider ids, a label change by the label id. Both must follow the rename or
            // the replay cannot find the folder.
            let ops: Vec<(String, String)> = {
                let mut stmt = tx.prepare("SELECT id, kind_json FROM pending_operations WHERE account_id=?1 AND state != 'applied'")?;
                let rows = stmt.query_map([&account.0], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            for (id, json) in ops {
                let mut kind = match serde_json::from_str::<OperationKind>(&json) {
                    Ok(k) => k,
                    Err(e) => {
                        tracing::warn!(op_id = %id, error = %e, "ignoring corrupt kind_json during folder rename");
                        continue;
                    }
                };
                let mut changed = false;
                match &mut kind {
                    OperationKind::DeleteForever { provider_ids, .. } => {
                        for pid in provider_ids.iter_mut() {
                            if let Some((old, new)) = id_prefixes.iter().find(|(old, _)| pid.0.starts_with(old.as_str())) {
                                pid.0 = format!("{new}{}", &pid.0[old.len()..]);
                                changed = true;
                            }
                        }
                    }
                    OperationKind::AddLabel { label_id, .. } | OperationKind::RemoveLabel { label_id, .. } => {
                        if let Some((_, new)) = id_changes.iter().find(|(old, _)| *old == label_id) {
                            *label_id = (*new).clone();
                            changed = true;
                        }
                    }
                    _ => {}
                }
                if changed {
                    tx.execute("UPDATE pending_operations SET kind_json=?2 WHERE id=?1", params![id, serde_json::to_string(&kind)?])?;
                }
            }
            Ok(())
        })
    }

    /// Records a folder deleted at the provider. `with_messages` also removes the messages
    /// filed in it (IMAP deletes them with the folder); otherwise they only lose the label.
    pub fn delete_label(&self, account: &AccountId, id: &LabelId, with_messages: bool) -> Result<()> {
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Label, account, [id.0.as_str()])?;
            let track_snoozes = snooze::has_any_snoozes_tx(tx)?;
            let had_inbox_before = if track_snoozes {
                snooze::snapshot_snoozed_inbox_tx(tx)?
            } else {
                HashSet::new()
            };
            let affected: Vec<ConversationId> = if track_snoozes {
                let mut stmt = tx.prepare_cached(
                    "SELECT DISTINCT m.conversation_id
                     FROM messages m
                     JOIN message_labels ml ON ml.message_id = m.id
                     WHERE m.account_id=?1 AND ml.label_id=?2",
                )?;
                let rows = stmt.query_map(params![account.0, id.0], |r| Ok(ConversationId(r.get(0)?)))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            if with_messages {
                tx.execute("DELETE FROM messages WHERE account_id=?1 AND id IN (SELECT message_id FROM message_labels WHERE label_id=?2)", params![account.0, id.0])?;
            }
            tx.execute("DELETE FROM labels WHERE id=?1", [&id.0])?;
            if !affected.is_empty() {
                let pairs: Vec<(AccountId, ConversationId)> = affected
                    .iter()
                    .map(|c| (account.clone(), c.clone()))
                    .collect();
                snooze::prune_empty_snoozes_tx(tx, &pairs)?;
                snooze::evict_stale_snoozes_for_conversations_tx(tx, account, &affected, &had_inbox_before)?;
            }
            Ok(())
        })
    }

    pub fn upsert_label(&self, label: &Label) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO labels(id, account_id, kind, name, provider_id, color, sort_order) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, name=excluded.name, provider_id=excluded.provider_id, color=excluded.color, sort_order=excluded.sort_order",
                params![label.id.0, label.account_id.0, label.kind.as_key(), label.name, label.provider_id.as_ref().map(|p| &p.0), label.color, label.sort_order],
            )?;
            Ok(())
        })
    }

    pub fn labels(&self, account: &AccountId) -> Result<Vec<Label>> {
        self.with_read(|c| labels_tx(c, account))
    }

    pub fn label_by_kind(&self, account: &AccountId, kind: LabelKind) -> Result<Option<Label>> {
        self.with_read(|c| {
            Ok(c.query_row(
                "SELECT id, account_id, kind, name, provider_id, color, sort_order FROM labels WHERE account_id=?1 AND kind=?2 LIMIT 1",
                params![account.0, kind.as_key()],
                row_to_label,
            )
            .optional()?)
        })
    }

    // ----------------------------------------------------------------- messages

    /// Inserts or replaces messages, including their labels and attachments.
    pub fn upsert_messages(&self, messages: &[Message]) -> Result<()> {
        self.with_tx(|tx| {
            let track_snoozes = snooze::has_any_snoozes_tx(tx)?;
            let had_inbox_before = if track_snoozes {
                snooze::snapshot_snoozed_inbox_tx(tx)?
            } else {
                HashSet::new()
            };
            for m in messages {
                upsert_message_tx(tx, m)?;
            }
            if track_snoozes {
                snooze::wake_snoozes_for_incoming_tx(tx, messages)?;
                snooze::evict_stale_snoozes_for_messages_tx(tx, messages, &had_inbox_before)?;
            }
            Ok(())
        })
    }

    /// Merges messages downloaded from the provider into local state.
    ///
    /// Messages referenced by pending local operations keep their local flags and labels
    /// (the pending intent wins until it is replayed). A download without a cached body
    /// keeps the body already on disk.
    pub fn merge_remote_messages(&self, messages: &[Message], protected: &BTreeSet<MessageId>) -> Result<()> {
        // For local-primary accounts (POP3) read, star and label state exists only here: a
        // message served again by the provider (a retried download, a re-parse) must not
        // reset what the user did to it.
        let mut local_primary: HashSet<AccountId> = HashSet::new();
        for account in messages.iter().map(|m| &m.account_id).collect::<HashSet<_>>() {
            if self.is_local_primary(account)? {
                local_primary.insert(account.clone());
            }
        }
        self.with_tx(|tx| {
            let track_snoozes = snooze::has_any_snoozes_tx(tx)?;
            let had_inbox_before = if track_snoozes {
                snooze::snapshot_snoozed_inbox_tx(tx)?
            } else {
                HashSet::new()
            };
            let mut merged_for_snooze: Vec<Message> = if track_snoozes {
                Vec::with_capacity(messages.len())
            } else {
                Vec::new()
            };
            for incoming in messages {
                let load_bodies = incoming.body.is_cached();
                let mut existing = load_messages_with(tx, "WHERE m.id=?1", params![incoming.id.0], load_bodies)?.pop();
                let mut merged = incoming.clone();
                let mut skip_body_write = false;
                if let Some(local) = existing.as_ref() {
                    if merged.conversation_id.0.is_empty() {
                        // A header-only refresh from a provider without thread ids keeps the
                        // conversation the message was threaded into.
                        merged.conversation_id = local.conversation_id.clone();
                    }
                    if !merged.body.is_cached() {
                        // A header-only row (IMAP flag refresh, new mail before its body
                        // arrives) must not blank what the body download already filled in.
                        if merged.snippet.is_empty() {
                            merged.snippet = local.snippet.clone();
                        }
                        if merged.invitation.is_none() {
                            merged.invitation = local.invitation.clone();
                        }
                        if merged.read_receipt.is_none() {
                            merged.read_receipt = local.read_receipt.clone();
                        }
                        if merged.from == local.from
                            && merged.to == local.to
                            && merged.cc == local.cc
                            && merged.snippet == local.snippet
                        {
                            // Body, people, and snippet are unchanged: skip reading/rewriting
                            // message_bodies and skip html_to_text / FTS re-tokenization.
                            skip_body_write = true;
                        } else {
                            let body: Option<(Option<String>, Option<String>)> = tx
                                .prepare_cached("SELECT body_text, body_html FROM message_bodies WHERE message_id=?1")?
                                .query_row([&incoming.id.0], |r| Ok((r.get(0)?, r.get(1)?)))
                                .optional()?;
                            if let Some((text, html)) = body {
                                merged.body = Body { text, html };
                            }
                        }
                    } else if merged.body == local.body
                        && merged.from == local.from
                        && merged.to == local.to
                        && merged.cc == local.cc
                        && merged.snippet == local.snippet
                    {
                        skip_body_write = true;
                    }
                    if merged.attachments.is_empty() {
                        merged.attachments = local.attachments.clone();
                    } else {
                        // Keep downloaded attachment files.
                        for a in &mut merged.attachments {
                            if let Some(l) = local.attachments.iter().find(|l| l.filename == a.filename && l.size_bytes == a.size_bytes) {
                                a.local_path = l.local_path.clone();
                            }
                        }
                    }
                    if merged.focus_override.is_none() {
                        merged.focus_override = local.focus_override;
                    }
                    if protected.contains(&incoming.id) || local_primary.contains(&incoming.account_id) {
                        merged.is_read = local.is_read;
                        merged.is_starred = local.is_starred;
                        merged.label_ids = local.label_ids.clone();
                    }
                }
                upsert_message_diff_tx(tx, &merged, existing.as_ref(), skip_body_write)?;
                if track_snoozes {
                    merged_for_snooze.push(merged);
                }
                existing.take();
            }
            if track_snoozes {
                snooze::wake_snoozes_for_incoming_tx(tx, &merged_for_snooze)?;
                snooze::evict_stale_snoozes_for_messages_tx(tx, &merged_for_snooze, &had_inbox_before)?;
            }
            Ok(())
        })
    }

    /// Removes messages deleted at the provider.
    pub fn delete_messages(&self, ids: &[MessageId]) -> Result<usize> {
        self.with_tx(|tx| {
            let affected: Vec<(AccountId, ConversationId)> = if !ids.is_empty() && snooze::has_any_snoozes_tx(tx)? {
                let mut lookup = tx.prepare_cached("SELECT account_id, conversation_id FROM messages WHERE id=?1")?;
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for id in ids {
                    if let Some(pair) = lookup
                        .query_row([&id.0], |r| Ok((AccountId(r.get(0)?), ConversationId(r.get(1)?))))
                        .optional()?
                    {
                        if seen.insert(pair.clone()) {
                            out.push(pair);
                        }
                    }
                }
                out
            } else {
                Vec::new()
            };
            let mut stmt = tx.prepare_cached("DELETE FROM messages WHERE id=?1")?;
            let mut n = 0;
            for id in ids {
                n += stmt.execute([&id.0])?;
            }
            if !affected.is_empty() {
                snooze::prune_empty_snoozes_tx(tx, &affected)?;
            }
            Ok(n)
        })
    }

    pub fn message_count(&self, account: &AccountId) -> Result<usize> {
        self.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM messages WHERE account_id=?1", [&account.0], |r| r.get::<_, i64>(0))? as usize))
    }

    pub fn message(&self, id: &MessageId) -> Result<Option<Message>> {
        self.with_read_tx(|tx| {
            let mut found = load_messages(tx, "WHERE m.id=?1", params![id.0])?;
            Ok(found.pop())
        })
    }

    pub fn messages_in_conversation(&self, account: &AccountId, conversation: &ConversationId) -> Result<Vec<Message>> {
        self.with_read_tx(|tx| {
            let mut msgs = load_messages(tx, "WHERE m.account_id=?1 AND m.conversation_id=?2", params![account.0, conversation.0])?;
            msgs.sort_by_key(|m| m.date);
            Ok(msgs)
        })
    }

    /// Incoming RFC 8098 read/disposition receipts within `account` whose
    /// `Original-Message-ID` matches `original_rfc_message_id`, oldest first.
    pub fn read_receipts_for_message(
        &self,
        account: &AccountId,
        original_rfc_message_id: &str,
    ) -> Result<Vec<ConfirmedReadReceipt>> {
        let normalized = overlook_core::threading::normalize_message_id(original_rfc_message_id);
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT m.id, m.date, m.from_json, rr.receipt_json
                 FROM message_read_receipts rr
                 JOIN messages m ON m.id = rr.message_id
                 WHERE m.account_id = ?1 AND rr.original_message_id = ?2
                 ORDER BY m.date ASC, m.id ASC",
            )?;
            let rows = stmt.query_map(params![account.0, normalized], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, received_at, from_json, receipt_json) = row?;
                let sender: Address = serde_json::from_str(&from_json)?;
                match serde_json::from_str::<ReadReceipt>(&receipt_json) {
                    Ok(receipt) => out.push(ConfirmedReadReceipt {
                        receipt_message_id: MessageId(id),
                        received_at,
                        sender,
                        receipt,
                    }),
                    Err(e) => {
                        tracing::warn!(message_id = %id, error = %e, "corrupt message_read_receipts.receipt_json");
                    }
                }
            }
            Ok(out)
        })
    }

    /// All messages of an account (prototype scale). Used to compute conversation lists.
    pub fn messages_for_account(&self, account: &AccountId) -> Result<Vec<Message>> {
        self.with_read_tx(|tx| load_messages(tx, "WHERE m.account_id=?1", params![account.0]))
    }

    /// Every message of an account without bodies: enough for lists, counts and address
    /// lookups, at a fraction of the cost of [`Store::messages_for_account`].
    pub fn message_headers_for_account(&self, account: &AccountId) -> Result<Vec<Message>> {
        self.with_read_tx(|tx| load_messages_with(tx, "WHERE m.account_id=?1", params![account.0], false))
    }

    /// Every message of an account without its body, with labels, pending changes and
    /// Focused Inbox rules: enough to build any conversation list or count in memory.
    pub fn mail_index(&self, account: &AccountId) -> Result<MailIndex> {
        self.with_read_tx(|tx| {
            let labels = labels_tx(tx, account)?;
            let messages = load_messages_with(tx, "WHERE m.account_id=?1", params![account.0], false)?;
            let pending = pending_message_ids_tx(tx, account)?;
            let rules = focus_rules_tx(tx, account)?
                .into_iter()
                .map(|r| (r.email.to_ascii_lowercase(), r.focused))
                .collect();
            let snoozes = snooze::snoozes_map_tx(tx, account)?;
            Ok(MailIndex::new(labels, messages, pending, rules).with_snoozes(snoozes))
        })
    }

    /// Conversation summaries for a mailbox view, newest first. `focus` splits the Inbox
    /// into Focused and Other; `None` shows everything.
    pub fn conversations(
        &self,
        account: &AccountId,
        owner_email: &str,
        view: &MailboxView,
        filter: ListFilter,
        focus: Option<FocusTab>,
    ) -> Result<Vec<ConversationSummary>> {
        Ok(self.mail_index(account)?.conversations(owner_email, view, filter, focus))
    }

    /// Unread conversation count for Inbox, starred count, and so on, for sidebar badges.
    pub fn view_count(&self, account: &AccountId, owner_email: &str, view: &MailboxView, focus: Option<FocusTab>) -> Result<usize> {
        Ok(self.mail_index(account)?.view_count(owner_email, view, focus))
    }

    // ------------------------------------------------------------ focused inbox

    pub fn focus_rules(&self, account: &AccountId) -> Result<Vec<FocusRule>> {
        self.with_read(|c| focus_rules_tx(c, account))
    }

    /// Sets (or with `None` clears) the standing rule for a sender.
    pub fn set_focus_rule(&self, account: &AccountId, email: &str, focused: Option<bool>) -> Result<()> {
        self.set_focus_override_and_rule(account, &[], focused, Some(email))
    }

    /// Per-message override for Focused Inbox (`None` clears it).
    pub fn set_focus_override(&self, account: &AccountId, ids: &[MessageId], focused: Option<bool>) -> Result<()> {
        self.set_focus_override_and_rule(account, ids, focused, None)
    }

    /// Saves a Focused Inbox move and its optional sender rule in one transaction.
    pub fn set_focus_override_and_rule(
        &self,
        account: &AccountId,
        ids: &[MessageId],
        focused: Option<bool>,
        sender: Option<&str>,
    ) -> Result<()> {
        self.with_tx(|tx| set_focus_override_and_rule_tx(tx, account, ids, focused, sender))
    }

    /// Lowercase addresses the account owner has sent mail to.
    pub fn sent_recipients(&self, account: &AccountId) -> Result<HashSet<String>> {
        self.with_read(|c| {
            let mut stmt = c.prepare_cached("SELECT to_json, cc_json FROM messages WHERE account_id=?1 AND is_outgoing=1")?;
            let rows = stmt.query_map([&account.0], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = HashSet::new();
            for row in rows {
                let (to_json, cc_json) = row?;
                let to: Vec<Address> = serde_json::from_str(&to_json)?;
                let cc: Vec<Address> = serde_json::from_str(&cc_json)?;
                for a in to.iter().chain(cc.iter()) {
                    out.insert(a.email.to_ascii_lowercase());
                }
            }
            Ok(out)
        })
    }

    // ---------------------------------------------------------------- calendars

    /// Replaces the account's calendars with the provider's list, keeping the user's
    /// visibility choices for calendars that still exist.
    pub fn replace_calendars(&self, account: &AccountId, calendars: &[Calendar]) -> Result<()> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare("SELECT id, visible FROM calendars WHERE account_id=?1")?;
            let existing: HashMap<String, bool> = stmt
                .query_map([&account.0], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            drop(stmt);
            for c in calendars {
                let visible = existing.get(&c.id.0).copied().unwrap_or(c.visible);
                tx.execute(
                    "INSERT INTO calendars(id, account_id, provider_id, name, color, is_primary, can_edit, visible, sort_order, default_reminders_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                     ON CONFLICT(id) DO UPDATE SET provider_id=excluded.provider_id, name=excluded.name, color=excluded.color, is_primary=excluded.is_primary,
                       can_edit=excluded.can_edit, visible=excluded.visible, sort_order=excluded.sort_order, default_reminders_json=excluded.default_reminders_json",
                    params![c.id.0, c.account_id.0, c.provider_id.as_ref().map(|p| &p.0), c.name, c.color, c.is_primary, c.can_edit, visible, c.sort_order, serde_json::to_string(&c.default_reminders)?],
                )?;
            }
            let keep: Vec<&str> = calendars.iter().map(|c| c.id.0.as_str()).collect();
            for id in existing.keys().filter(|id| !keep.contains(&id.as_str())) {
                tx.execute("DELETE FROM calendars WHERE id=?1", [id])?;
            }
            Ok(())
        })
    }

    pub fn calendars(&self, account: &AccountId) -> Result<Vec<Calendar>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT id, account_id, provider_id, name, color, is_primary, can_edit, visible, sort_order, default_reminders_json FROM calendars WHERE account_id=?1 ORDER BY is_primary DESC, sort_order, name")?;
            let rows = stmt.query_map([&account.0], |r| {
                let id: String = r.get(0)?;
                let reminders_json: String = r.get(9)?;
                let default_reminders = serde_json::from_str(&reminders_json).unwrap_or_else(|e| {
                    tracing::warn!(calendar_id = %id, error = %e, "corrupt calendars.default_reminders_json");
                    Vec::new()
                });
                Ok(Calendar {
                    id: CalendarId(id),
                    account_id: AccountId(r.get(1)?),
                    provider_id: r.get::<_, Option<String>>(2)?.map(ProviderId),
                    name: r.get(3)?,
                    color: r.get(4)?,
                    is_primary: r.get(5)?,
                    can_edit: r.get(6)?,
                    visible: r.get(7)?,
                    sort_order: r.get(8)?,
                    default_reminders,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    pub fn set_calendar_visible(&self, account: &AccountId, id: &CalendarId, visible: bool) -> Result<()> {
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Calendar, account, [id.0.as_str()])?;
            tx.execute("UPDATE calendars SET visible=?2 WHERE id=?1 AND account_id=?3", params![id.0, visible, account.0])?;
            Ok(())
        })
    }

    pub fn upsert_events(&self, events: &[Event]) -> Result<()> {
        self.with_tx(|tx| {
            for e in events {
                upsert_event_tx(tx, e)?;
            }
            Ok(())
        })
    }

    pub fn delete_events(&self, ids: &[EventId]) -> Result<usize> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached("DELETE FROM events WHERE id=?1")?;
            let mut n = 0;
            for id in ids {
                n += stmt.execute([&id.0])?;
            }
            Ok(n)
        })
    }

    pub fn event_by_ical_uid(&self, account: &AccountId, uid: &str) -> Result<Option<Event>> {
        self.with_read(|c| {
            let mut found = load_events(c, "WHERE e.account_id=?1 AND e.ical_uid=?2 AND e.status != 'cancelled' ORDER BY e.start", params![account.0, uid])?;
            // Prefer the next upcoming instance for recurring series.
            let now_ms = now();
            let upcoming = found.iter().position(|e| e.end >= now_ms);
            Ok(match upcoming {
                Some(i) => Some(found.swap_remove(i)),
                None => found.pop(),
            })
        })
    }

    /// Events (visible calendars) starting within `[from, to)`, for reminders.
    pub fn events_starting_between(&self, account: &AccountId, from: Timestamp, to: Timestamp) -> Result<Vec<Event>> {
        self.with_read(|c| {
            load_events(
                c,
                "JOIN calendars cal ON cal.id = e.calendar_id WHERE e.account_id=?1 AND cal.visible=1 AND e.start >= ?2 AND e.start < ?3 AND e.status != 'cancelled' AND e.all_day = 0",
                params![account.0, from, to],
            )
        })
    }

    pub fn event(&self, id: &EventId) -> Result<Option<Event>> {
        if CalendarSubscription::is_subscription_event_id(id) {
            return self.subscription_event(id);
        }
        self.with_read(|c| Ok(load_events(c, "WHERE e.id=?1", params![id.0])?.pop()))
    }

    /// Events of visible calendars overlapping `[from, to)`, cancelled ones excluded, with
    /// `pending` set for events referenced by queued operations.
    pub fn events_between(&self, account: &AccountId, from: Timestamp, to: Timestamp) -> Result<Vec<Event>> {
        self.with_read_tx(|tx| {
            let pending: HashSet<EventId> = pending_operations_tx(tx, account)?
                .iter()
                .filter_map(|op| op.kind.event_id().cloned())
                .collect();
            let mut events = load_events(
                tx,
                "JOIN calendars cal ON cal.id = e.calendar_id WHERE e.account_id=?1 AND cal.visible=1 AND e.start < ?3 AND e.end > ?2 AND e.status != 'cancelled'",
                params![account.0, from, to],
            )?;
            for e in &mut events {
                e.pending |= pending.contains(&e.id);
            }
            events.sort_by_key(|e| (e.start, e.end));
            Ok(events)
        })
    }

    /// Writes a local event change and its pending operation atomically.
    pub fn apply_event_change(&self, account: &AccountId, event: &Event, kind: OperationKind) -> Result<PendingOperation> {
        self.with_tx(|tx| Self::apply_event_change_tx(tx, account, event, kind))
    }

    fn apply_event_change_tx(tx: &Connection, account: &AccountId, event: &Event, kind: OperationKind) -> Result<PendingOperation> {
        let ts = now();
        ensure_same_account(&event.account_id, account, "event")?;
        ensure_owned(tx, Owned::Calendar, account, [event.calendar_id.0.as_str()])?;
        ensure_owned(tx, Owned::Event, account, [event.id.0.as_str()])?;
        caldav::reject_caldav_write(tx, &event.calendar_id)?;
        upsert_event_tx(tx, event)?;
        insert_operation_tx(tx, account, kind, ts)
    }

    /// Removes an event locally and queues its deletion.
    pub fn delete_event_locally(&self, account: &AccountId, event: &Event) -> Result<PendingOperation> {
        self.delete_event_locally_scoped(account, event, RecurrenceScope::This)
    }

    /// The local occurrences of `event`'s series that `scope` covers, `event` included.
    fn series_members_tx(tx: &Connection, account: &AccountId, event: &Event, scope: RecurrenceScope) -> Result<Vec<Event>> {
        let Some(master) = event.recurring_event_id.as_deref().filter(|_| scope != RecurrenceScope::This) else { return Ok(vec![event.clone()]) };
        let mut members = load_events(tx, "WHERE e.account_id=?1 AND e.calendar_id=?2 AND e.recurring_event_id=?3 ORDER BY e.start", params![account.0, event.calendar_id.0, master])?;
        if scope == RecurrenceScope::Following {
            let split = event.split_point();
            members.retain(|m| m.id == event.id || m.split_point() >= split);
        }
        if !members.iter().any(|m| m.id == event.id) {
            members.push(event.clone());
        }
        Ok(members)
    }

    /// Removes an event, or the part of its series `scope` names, and queues one deletion.
    pub fn delete_event_locally_scoped(&self, account: &AccountId, event: &Event, scope: RecurrenceScope) -> Result<PendingOperation> {
        self.with_tx(|tx| Self::delete_event_locally_scoped_tx(tx, account, event, scope))
    }

    fn delete_event_locally_scoped_tx(tx: &Connection, account: &AccountId, event: &Event, scope: RecurrenceScope) -> Result<PendingOperation> {
        let ts = now();
        ensure_owned(tx, Owned::Calendar, account, [event.calendar_id.0.as_str()])?;
        ensure_owned(tx, Owned::Event, account, [event.id.0.as_str()])?;
        caldav::reject_caldav_write(tx, &event.calendar_id)?;
        for member in Self::series_members_tx(tx, account, event, scope)? {
            tx.execute("DELETE FROM events WHERE id=?1", [&member.id.0])?;
        }
        insert_operation_tx(
            tx,
            account,
            OperationKind::DeleteEvent {
                event_id: event.id.clone(),
                calendar_id: event.calendar_id.clone(),
                provider_id: event.provider_id.clone(),
                scope,
                recurring_event_id: event.recurring_event_id.clone(),
                original_start: Some(event.split_point()),
            },
            ts,
        )
    }

    /// Saves an edited occurrence and, for a wider scope, applies the same edit to the other
    /// local occurrences the scope covers: texts and settings as given, times shifted by the
    /// same amount, with the duration of the edited one. One operation carries the scope.
    pub fn apply_series_change(&self, account: &AccountId, event: &Event, scope: RecurrenceScope) -> Result<PendingOperation> {
        self.with_tx(|tx| Self::apply_series_change_tx(tx, account, event, scope))
    }

    fn apply_series_change_tx(tx: &Connection, account: &AccountId, event: &Event, scope: RecurrenceScope) -> Result<PendingOperation> {
        let ts = now();
        ensure_same_account(&event.account_id, account, "event")?;
        let duration = event.end - event.start;
        ensure_owned(tx, Owned::Calendar, account, [event.calendar_id.0.as_str()])?;
        ensure_owned(tx, Owned::Event, account, [event.id.0.as_str()])?;
        caldav::reject_caldav_write(tx, &event.calendar_id)?;
        let before = load_events(tx, "WHERE e.id=?1", params![event.id.0])?.pop();
        let delta = before.as_ref().map(|b| event.start - b.start).unwrap_or(0);
        let members = before.as_ref().map(|b| Self::series_members_tx(tx, account, b, scope)).transpose()?.unwrap_or_default();
        for member in members {
            if member.id == event.id {
                continue;
            }
            let mut m = member;
            m.summary = event.summary.clone();
            m.description = event.description.clone();
            m.location = event.location.clone();
            m.color = event.color.clone();
            m.reminders = event.reminders.clone();
            m.attendees = event.attendees.clone();
            m.wants_conference = event.wants_conference;
            m.start += delta;
            m.end = m.start + duration;
            m.all_day = event.all_day;
            m.updated = ts;
            upsert_event_tx(tx, &m)?;
        }
        upsert_event_tx(tx, event)?;
        insert_operation_tx(tx, account, OperationKind::UpdateEvent { event_id: event.id.clone(), scope }, ts)
    }

    /// Provider ids of messages that carry a calendar attachment but no parsed invitation
    /// (stored before invitation parsing existed).
    /// Provider ids of messages whose HTML embeds `cid:` images but whose attachments were
    /// stored before `Content-ID` was recorded.
    pub fn messages_needing_inline_parse(&self, account: &AccountId) -> Result<Vec<ProviderId>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT DISTINCT m.provider_id FROM messages m
                 JOIN message_bodies b ON b.message_id = m.id
                 WHERE m.account_id=?1 AND m.provider_id IS NOT NULL
                   AND b.body_html IS NOT NULL AND b.body_html LIKE '%cid:%'
                   AND NOT EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id AND a.content_id IS NOT NULL)",
            )?;
            let rows = stmt.query_map([&account.0], |r| Ok(ProviderId(r.get(0)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    pub fn messages_needing_invitation_parse(&self, account: &AccountId) -> Result<Vec<ProviderId>> {
        self.with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT DISTINCT m.provider_id FROM messages m JOIN attachments a ON a.message_id = m.id
                 WHERE m.account_id=?1 AND m.invitation_json IS NULL AND m.provider_id IS NOT NULL
                   AND (a.mime_type LIKE 'text/calendar%' OR a.mime_type LIKE 'application/ics%' OR lower(a.filename) LIKE '%.ics')",
            )?;
            let rows = stmt.query_map([&account.0], |r| Ok(ProviderId(r.get(0)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    // -------------------------------------------------------------- attachments

    pub fn set_attachment_local_path(&self, id: &AttachmentId, path: Option<&str>) -> Result<()> {
        self.with_conn(|c| {
            c.execute("UPDATE attachments SET local_path=?2 WHERE id=?1", params![id.0, path])?;
            Ok(())
        })
    }

    // ------------------------------------------------------- local changes + ops

    /// Applies a local change and records its pending operation atomically.
    pub fn apply_change(&self, account: &AccountId, change: LocalChange) -> Result<PendingOperation> {
        let ts = now();
        self.with_tx(|tx| apply_queued_change_tx(tx, account, change, ts))
    }

    pub fn pending_operations(&self, account: &AccountId) -> Result<Vec<PendingOperation>> {
        self.with_read(|c| pending_operations_tx(c, account))
    }

    pub fn pending_count(&self, account: &AccountId) -> Result<usize> {
        self.with_read(|c| pending_count_tx(c, account))
    }

    /// Message ids referenced by operations that have not been applied yet.
    /// Events touched by operations that have not reached the provider yet. A download must
    /// not overwrite or resurrect them (for example a deleted event the server still lists).
    pub fn pending_event_ids(&self, account: &AccountId) -> Result<BTreeSet<EventId>> {
        let ops = self.pending_operations(account)?;
        Ok(ops.iter().filter_map(|op| op.kind.event_id().cloned()).collect())
    }

    pub fn pending_message_ids(&self, account: &AccountId) -> Result<BTreeSet<MessageId>> {
        self.with_read(|c| pending_message_ids_tx(c, account))
    }

    pub fn set_operation_state(&self, id: &OperationId, state: OperationState, error: Option<&str>) -> Result<()> {
        self.with_conn(|c| {
            let bump = matches!(state, OperationState::InFlight) as i64;
            c.execute(
                "UPDATE pending_operations SET state=?2, last_error=?3, attempts=attempts+?4, updated_at=?5 WHERE id=?1",
                params![id.0, state.as_key(), error, bump, now()],
            )?;
            Ok(())
        })
    }

    /// Removes applied operations older than `before`.
    pub fn prune_applied(&self, before: Timestamp) -> Result<usize> {
        self.with_conn(|c| Ok(c.execute("DELETE FROM pending_operations WHERE state='applied' AND updated_at < ?1", [before])?))
    }

    // ------------------------------------------------------------------- drafts

    pub fn save_draft(&self, draft: &Draft) -> Result<()> {
        self.with_tx(|tx| save_draft_tx(tx, draft))
    }

    /// Saves a draft only while it is still being edited (or new) and only over an older
    /// copy. A background save that lands late must neither turn a queued message back into
    /// a draft nor replace text saved after it.
    pub fn save_editing_draft(&self, draft: &Draft) -> Result<bool> {
        self.with_tx(|tx| {
            let current = load_drafts(tx, "WHERE d.id=?1", params![draft.id.0])?.pop();
            if current.is_some_and(|d| d.state != DraftState::Editing || d.updated_at > draft.updated_at) {
                return Ok(false);
            }
            save_draft_tx(tx, draft)?;
            Ok(true)
        })
    }

    pub fn draft(&self, id: &DraftId) -> Result<Option<Draft>> {
        self.with_read_tx(|tx| {
            let mut found = load_drafts(tx, "WHERE d.id=?1", params![id.0])?;
            Ok(found.pop())
        })
    }

    /// Drafts of an account. `outbox` selects Outbox states instead of editing drafts.
    pub fn drafts(&self, account: &AccountId, outbox: bool) -> Result<Vec<Draft>> {
        let mut drafts = self.drafts_for_account(account)?;
        drafts.retain(|d| d.state.is_outbox() == outbox);
        Ok(drafts)
    }

    /// Drafts and Outbox items from one account snapshot, newest first.
    pub fn drafts_for_account(&self, account: &AccountId) -> Result<Vec<Draft>> {
        self.with_read_tx(|tx| {
            let mut all = load_drafts(tx, "WHERE d.account_id=?1", params![account.0])?;
            all.sort_by_key(|d| std::cmp::Reverse(d.updated_at));
            Ok(all)
        })
    }

    pub fn delete_draft(&self, account: &AccountId, id: &DraftId) -> Result<()> {
        self.with_tx(|tx| delete_draft_tx(tx, account, id))
    }

    /// Moves a draft to the Outbox and queues its send in the same transaction.
    pub fn queue_send(&self, draft: &Draft) -> Result<PendingOperation> {
        self.with_tx(|tx| queue_send_tx(tx, draft).map(|(_, operation)| operation))
    }

    /// Returns a cancellable Outbox item to editing and removes its send operation.
    pub fn cancel_send(&self, account: &AccountId, id: &DraftId) -> Result<Draft> {
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Draft, account, [id.0.as_str()])?;
            let draft = load_drafts(tx, "WHERE d.id=?1", params![id.0])?
                .pop()
                .ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
            cancel_send_tx(tx, draft, true).map(|(draft, _)| draft)
        })
    }

    /// Claims a send under the account's mail sync lease. The replay plan can be stale:
    /// cancellation, resend, or another claim may have changed it since it was read.
    /// The returned flag means an earlier submission may have reached the provider.
    pub fn claim_send(&self, op: &PendingOperation, undo_ms: i64) -> Result<Option<(Draft, bool)>> {
        let OperationKind::SendDraft { draft_id } = &op.kind else {
            return Err(StoreError::Invalid("Expected a send operation.".into()));
        };
        self.with_tx(|tx| {
            let current = tx.query_row(
                "SELECT id, account_id, seq, kind_json, state, attempts, last_error, created_at, updated_at
                 FROM pending_operations WHERE id=?1 AND account_id=?2",
                params![op.id.0, op.account_id.0],
                row_to_operation,
            ).optional()?;
            if current.as_ref() != Some(op) || op.state == OperationState::Applied {
                return Ok(None);
            }

            let Some(mut draft) = load_drafts(tx, "WHERE d.id=?1 AND d.account_id=?2", params![draft_id.0, op.account_id.0])?.pop() else {
                // An orphaned intent has no message to submit. It has no delivery receipt.
                tx.execute("DELETE FROM pending_operations WHERE id=?1", [&op.id.0])?;
                return Ok(None);
            };
            let reconcile = match (&draft.state, op.state) {
                (DraftState::Sending | DraftState::Uncertain, _)
                | (DraftState::Queued | DraftState::Failed(_), OperationState::InFlight | OperationState::Uncertain) => true,
                (DraftState::Queued, OperationState::Pending) => false,
                _ => return Ok(None),
            };
            let ts = now();
            if !reconcile && ts - op.created_at < undo_ms {
                return Ok(None);
            }
            tx.execute(
                "UPDATE pending_operations SET state='in-flight', attempts=attempts+1, last_error=NULL, updated_at=?2 WHERE id=?1",
                params![op.id.0, ts],
            )?;
            draft.state = DraftState::Sending;
            draft.updated_at = ts;
            set_draft_state_tx(tx, draft_id, &draft.state, ts)?;
            Ok(Some((draft, reconcile)))
        })
    }

    /// Records the outcome of a claimed attempt atomically with the Outbox state.
    pub fn finish_send_attempt(&self, op: &PendingOperation, draft_state: &DraftState, error: &str) -> Result<()> {
        let OperationKind::SendDraft { draft_id } = &op.kind else {
            return Err(StoreError::Invalid("Expected a send operation.".into()));
        };
        let state = match draft_state {
            DraftState::Queued => OperationState::Pending,
            DraftState::Uncertain => OperationState::Uncertain,
            DraftState::Failed(_) => OperationState::Failed,
            _ => return Err(StoreError::Invalid("Invalid send outcome.".into())),
        };
        self.with_tx(|tx| {
            let ts = now();
            let updated = tx.execute(
                "UPDATE pending_operations SET state=?3, last_error=?4, updated_at=?5
                 WHERE id=?1 AND account_id=?2 AND state='in-flight' AND attempts=?6",
                params![op.id.0, op.account_id.0, state.as_key(), error, ts, i64::from(op.attempts) + 1],
            )?;
            if updated != 1 {
                return Err(StoreError::Invalid("The send claim is no longer current.".into()));
            }
            set_draft_state_tx(tx, draft_id, draft_state, ts)
        })
    }

    /// Queues an uncertain or failed send again: the draft returns to `Queued` and its
    /// operation to `Pending`, so the next sync submits it (a fresh attempt, no reconcile).
    pub fn resend(&self, account: &AccountId, id: &DraftId) -> Result<Draft> {
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Draft, account, [id.0.as_str()])?;
            let mut found = load_drafts(tx, "WHERE d.id=?1", params![id.0])?;
            let mut draft = found.pop().ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
            if !matches!(draft.state, DraftState::Uncertain | DraftState::Failed(_)) {
                return Err(StoreError::Invalid("This message is not waiting on a decision.".into()));
            }
            draft.state = DraftState::Queued;
            draft.updated_at = now();
            save_draft_tx(tx, &draft)?;
            let n = tx.execute(
                "UPDATE pending_operations SET state='pending', last_error=NULL, updated_at=?3
                 WHERE account_id=?1 AND state IN ('uncertain','failed')
                   AND json_valid(kind_json)
                   AND json_extract(kind_json,'$.op')='send-draft'
                   AND json_extract(kind_json,'$.draft_id')=?2",
                params![account.0, id.0, now()],
            )?;
            if n == 0 {
                insert_operation_tx(tx, &draft.account_id, OperationKind::SendDraft { draft_id: draft.id.clone() }, now())?;
            }
            Ok(draft)
        })
    }

    /// Drops an uncertain or failed send together with its draft. The message may or may
    /// not have left the server; the user has decided not to send it again.
    pub fn discard_send(&self, account: &AccountId, id: &DraftId) -> Result<()> {
        self.with_tx(|tx| {
            ensure_owned(tx, Owned::Draft, account, [id.0.as_str()])?;
            let mut found = load_drafts(tx, "WHERE d.id=?1", params![id.0])?;
            let draft = found.pop().ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
            if !matches!(draft.state, DraftState::Uncertain | DraftState::Failed(_) | DraftState::Queued) {
                return Err(StoreError::Invalid("This message is already being sent.".into()));
            }
            tx.execute("DELETE FROM drafts WHERE id=?1", [&id.0])?;
            tx.execute(
                "DELETE FROM pending_operations
                 WHERE account_id=?1 AND state IN ('pending','uncertain','failed')
                   AND json_valid(kind_json)
                   AND json_extract(kind_json,'$.op')='send-draft'
                   AND json_extract(kind_json,'$.draft_id')=?2",
                params![account.0, id.0],
            )?;
            Ok(())
        })
    }

    pub fn set_draft_state(&self, id: &DraftId, state: &DraftState) -> Result<()> {
        self.with_conn(|c| set_draft_state_tx(c, id, state, now()))
    }

    /// Records provider acceptance: stores the sent message, removes the draft, and marks
    /// the send operation applied, all atomically.
    pub fn complete_send(&self, draft_id: &DraftId, op_id: &OperationId, sent: &Message) -> Result<()> {
        self.with_tx(|tx| {
            upsert_message_tx(tx, sent)?;
            tx.execute("DELETE FROM drafts WHERE id=?1", [&draft_id.0])?;
            tx.execute(
                "UPDATE pending_operations SET state='applied', last_error=NULL, updated_at=?2 WHERE id=?1",
                params![op_id.0, now()],
            )?;
            Ok(())
        })
    }

    // --------------------------------------------------------------- sync state

    pub fn account_status(&self, account: &AccountId) -> Result<AccountStatus> {
        self.with_read_tx(|tx| {
            let (state, last) = tx
                .query_row(
                    "SELECT state_json, last_successful_sync FROM sync_state WHERE account_id=?1",
                    [&account.0],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()?
                .map(|(s, l)| {
                    let state = serde_json::from_str::<SyncState>(&s).unwrap_or_else(|e| {
                        tracing::warn!(account = %account.0, error = %e, "corrupt sync_state.state_json");
                        SyncState::Offline
                    });
                    (state, l)
                })
                .unwrap_or((SyncState::Offline, None));
            let pending_operations = pending_count_tx(tx, account)?;
            let outbox_items: i64 = tx.query_row(
                "SELECT COUNT(*) FROM drafts
                 WHERE account_id=?1 AND json_valid(state_json)
                   AND json_extract(state_json, '$.state') IN ('queued','sending','uncertain','failed')",
                [&account.0],
                |r| r.get(0),
            )?;
            Ok(AccountStatus {
                state,
                last_successful_sync: last,
                pending_operations,
                outbox_items: outbox_items as usize,
            })
        })
    }

    pub fn set_sync_state(&self, account: &AccountId, state: &SyncState, successful_at: Option<Timestamp>) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO sync_state(account_id, state_json, last_successful_sync) VALUES(?1,?2,?3)
                 ON CONFLICT(account_id) DO UPDATE SET state_json=excluded.state_json,
                   last_successful_sync=COALESCE(excluded.last_successful_sync, sync_state.last_successful_sync)",
                params![account.0, serde_json::to_string(state)?, successful_at],
            )?;
            Ok(())
        })
    }

    /// Provider sync checkpoint (for Gmail, the history id). Saved transactionally with
    /// the downloaded changes by callers that use `with_tx` through [`Store::upsert_messages`].
    pub fn checkpoint(&self, account: &AccountId) -> Result<Option<String>> {
        self.with_read(|c| {
            Ok(c.query_row("SELECT checkpoint FROM sync_state WHERE account_id=?1", [&account.0], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten())
        })
    }

    pub fn set_checkpoint(&self, account: &AccountId, checkpoint: Option<&str>) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO sync_state(account_id, state_json, checkpoint) VALUES(?1, '{\"state\":\"offline\"}', ?2)
                 ON CONFLICT(account_id) DO UPDATE SET checkpoint=excluded.checkpoint",
                params![account.0, checkpoint],
            )?;
            Ok(())
        })
    }

    // ---------------------------------------------------------- server settings

    /// IMAP/POP3/SMTP server settings for an account. `None` for Gmail and Sample accounts,
    /// or before setup finished. Passwords are in the keyring, never here.
    pub fn servers(&self, account: &AccountId) -> Result<Option<MailServers>> {
        self.with_read(|c| {
            let raw: Option<String> = c.query_row("SELECT servers_json FROM account_servers WHERE account_id=?1", [&account.0], |r| r.get(0)).optional()?;
            Ok(match raw {
                Some(json) => Some(serde_json::from_str(&json)?),
                None => None,
            })
        })
    }

    pub fn set_servers(&self, account: &AccountId, servers: &MailServers) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO account_servers(account_id, servers_json) VALUES(?1,?2) ON CONFLICT(account_id) DO UPDATE SET servers_json=excluded.servers_json",
                params![account.0, serde_json::to_string(servers)?],
            )?;
            Ok(())
        })
    }

    /// Whether this device holds the only copy of the account's mail (POP3). Eviction must
    /// never touch such accounts, and [`Store::merge_remote_messages`] keeps their local
    /// flags and labels, which the provider cannot know.
    pub fn is_local_primary(&self, account: &AccountId) -> Result<bool> {
        self.with_read(|c| {
            let provider: Option<String> = c.query_row("SELECT provider FROM accounts WHERE id=?1", [&account.0], |r| r.get(0)).optional()?;
            Ok(provider.as_deref().and_then(ProviderKind::from_key) == Some(ProviderKind::Pop3))
        })
    }

    // ------------------------------------------------- identity and threading

    /// All messages of the account with this Message-ID, newest first. Several can exist
    /// legitimately (a Sent copy and a received copy; a message mid-move seen in two folders).
    pub fn messages_by_rfc_id(&self, account: &AccountId, rfc_id: &str) -> Result<Vec<Message>> {
        self.with_read_tx(|tx| load_messages(tx, "WHERE m.account_id=?1 AND m.rfc_message_id=?2", params![account.0, rfc_id]))
    }

    /// The newest message of the account with this Message-ID.
    pub fn message_by_rfc_id(&self, account: &AccountId, rfc_id: &str) -> Result<Option<Message>> {
        Ok(self.messages_by_rfc_id(account, rfc_id)?.into_iter().next())
    }

    /// Every stored message of the account that has a provider id, with its read and
    /// starred state, for a sync check against the provider's full list.
    pub fn message_states(&self, account: &AccountId) -> Result<Vec<(MessageId, ProviderId, bool, bool)>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT id, provider_id, is_read, is_starred FROM messages WHERE account_id=?1 AND provider_id IS NOT NULL")?;
            let rows = stmt.query_map([&account.0], |r| Ok((MessageId(r.get(0)?), ProviderId(r.get(1)?), r.get::<_, bool>(2)?, r.get::<_, bool>(3)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Whether the message identified by `pid` has a cached text or HTML body, without
    /// reading any body blobs.
    pub fn has_cached_body(&self, account: &AccountId, pid: &ProviderId) -> Result<bool> {
        self.with_read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM messages m
                     JOIN message_bodies b ON b.message_id = m.id
                     WHERE m.account_id=?1 AND m.provider_id=?2
                       AND (b.body_text IS NOT NULL OR b.body_html IS NOT NULL)
                 )",
            )?;
            Ok(stmt.query_row(params![account.0, pid.0], |r| r.get(0))?)
        })
    }

    /// Provider ids from `pids` whose messages already have a cached text or HTML body,
    /// without reading any body blobs.
    pub fn cached_body_provider_ids(&self, account: &AccountId, pids: &[ProviderId]) -> Result<HashSet<ProviderId>> {
        if pids.is_empty() {
            return Ok(HashSet::new());
        }
        self.with_read_tx(|tx| {
            let mut out = HashSet::new();
            let mut stmt = tx.prepare_cached(
                "SELECT 1 FROM messages m
                 JOIN message_bodies b ON b.message_id = m.id
                 WHERE m.account_id=?1 AND m.provider_id=?2
                   AND (b.body_text IS NOT NULL OR b.body_html IS NOT NULL)
                 LIMIT 1",
            )?;
            for pid in pids {
                if stmt.query_row(params![account.0, pid.0], |_| Ok(())).optional()?.is_some() {
                    out.insert(pid.clone());
                }
            }
            Ok(out)
        })
    }

    /// Sets read and starred as the provider has them (a sync check's repair). Only this
    /// account's messages are touched.
    pub fn set_remote_flags(&self, account: &AccountId, flags: &[(MessageId, bool, bool)]) -> Result<usize> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached("UPDATE messages SET is_read=?3, is_starred=?4 WHERE id=?1 AND account_id=?2")?;
            let mut n = 0;
            for (id, read, starred) in flags {
                n += stmt.execute(params![id.0, account.0, read, starred])?;
            }
            Ok(n)
        })
    }

    /// The local id of the message the provider knows by `provider_id`, if any.
    pub fn message_id_for_provider_id(&self, account: &AccountId, provider_id: &ProviderId) -> Result<Option<MessageId>> {
        self.with_read(|c| {
            Ok(c.query_row("SELECT id FROM messages WHERE account_id=?1 AND provider_id=?2", params![account.0, provider_id.0], |r| r.get::<_, String>(0))
                .optional()?
                .map(MessageId))
        })
    }

    /// The conversation a Message-ID belongs to: the conversation of the message that
    /// carries it, or of any stored message that replies to or references it. This is the
    /// lookup `overlook_core::threading::assign_conversations` needs, and the second clause
    /// is what lets a parent downloaded after its reply join the reply's conversation.
    pub fn conversation_for_rfc_id(&self, account: &AccountId, rfc_id: &str) -> Result<Option<ConversationId>> {
        self.with_read_tx(|tx| {
            let by_rfc: Option<(String, i64)> = tx
                .prepare_cached("SELECT conversation_id, date FROM messages WHERE account_id=?1 AND rfc_message_id=?2 ORDER BY +date DESC LIMIT 1")?
                .query_row(params![account.0, rfc_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let by_reply: Option<(String, i64)> = tx
                .prepare_cached(
                    "SELECT conversation_id, date FROM messages
                     WHERE account_id=?1 AND in_reply_to=?2 AND in_reply_to IS NOT NULL
                     ORDER BY date DESC LIMIT 1",
                )?
                .query_row(params![account.0, rfc_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let direct = match (by_rfc, by_reply) {
                (Some((c1, d1)), Some((c2, d2))) => Some(if d1 >= d2 { c1 } else { c2 }),
                (Some((c, _)), None) | (None, Some((c, _))) => Some(c),
                (None, None) => None,
            };
            if let Some(conv) = direct {
                return Ok(Some(ConversationId(conv)));
            }
            let via_references: Option<String> = tx
                .prepare_cached(
                    "SELECT m.conversation_id FROM message_references r
                     JOIN messages m ON m.id = r.message_id
                     WHERE r.account_id=?1 AND r.rfc_id=?2
                     ORDER BY m.date DESC LIMIT 1",
                )?
                .query_row(params![account.0, rfc_id], |r| r.get(0))
                .optional()?;
            Ok(via_references.map(ConversationId))
        })
    }

    /// Provider ids of every message carrying `label`. For IMAP this is the local view of a
    /// folder, diffed against the server's UID list to find deletions.
    pub fn provider_ids_for_label(&self, label: &LabelId) -> Result<Vec<ProviderId>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT m.provider_id FROM messages m JOIN message_labels ml ON ml.message_id = m.id WHERE ml.label_id=?1 AND m.provider_id IS NOT NULL ORDER BY m.date DESC")?;
            let rows = stmt.query_map([&label.0], |r| Ok(ProviderId(r.get(0)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Records provider-side identity changes reported after an operation was applied
    /// (an IMAP move gives the message a new UID in a new folder). Each message gets the new
    /// provider id and exactly that label, since a message lives in one folder.
    pub fn apply_provider_id_changes(&self, changes: &[(MessageId, ProviderId, LabelId)]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        self.with_tx(|tx| {
            for (message, provider_id, label) in changes {
                let n = tx.execute("UPDATE messages SET provider_id=?2 WHERE id=?1", params![message.0, provider_id.0])?;
                if n == 0 {
                    continue;
                }
                tx.execute("DELETE FROM message_labels WHERE message_id=?1", [&message.0])?;
                tx.execute("INSERT OR IGNORE INTO message_labels(message_id, label_id) VALUES(?1,?2)", params![message.0, label.0])?;
            }
            Ok(())
        })
    }

    // ------------------------------------------------------------ IMAP folders

    /// The account's IMAP folder rows, mirrored from the provider's checkpoint after each
    /// cycle. Diagnostic and settings-dialog reading only: the checkpoint is authoritative.
    pub fn imap_folders(&self, account: &AccountId) -> Result<Vec<ImapFolder>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT path, uidvalidity, highest_uid, highest_modseq, delimiter, special_use, subscribed FROM imap_folders WHERE account_id=?1 ORDER BY path")?;
            let rows = stmt.query_map([&account.0], |r| {
                Ok(ImapFolder {
                    path: r.get(0)?,
                    uidvalidity: r.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                    highest_uid: r.get::<_, i64>(2)? as u32,
                    highest_modseq: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    delimiter: r.get(4)?,
                    special_use: r.get(5)?,
                    subscribed: r.get::<_, i64>(6)? != 0,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Replaces the account's IMAP folder rows.
    pub fn replace_imap_folders(&self, account: &AccountId, folders: &[ImapFolder]) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM imap_folders WHERE account_id=?1", [&account.0])?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO imap_folders(account_id, path, uidvalidity, highest_uid, highest_modseq, delimiter, special_use, subscribed) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?;
            for f in folders {
                stmt.execute(params![
                    account.0,
                    f.path,
                    f.uidvalidity.map(i64::from),
                    i64::from(f.highest_uid),
                    f.highest_modseq.map(|v| v as i64),
                    f.delimiter,
                    f.special_use,
                    f.subscribed as i64
                ])?;
            }
            Ok(())
        })
    }

    /// The POP3 ledger rows mirrored from the provider's checkpoint (see [`Pop3Seen`]).
    pub fn pop3_seen(&self, account: &AccountId) -> Result<Vec<Pop3Seen>> {
        self.with_read(|c| {
            let mut stmt = c.prepare("SELECT uidl, seen_at, deleted_on_server FROM pop3_seen WHERE account_id=?1 ORDER BY seen_at, uidl")?;
            let rows = stmt.query_map([&account.0], |r| Ok(Pop3Seen { uidl: r.get(0)?, seen_at: r.get(1)?, deleted_on_server: r.get::<_, i64>(2)? != 0 }))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Replaces the account's POP3 ledger rows incrementally, touching only added, updated,
    /// or removed entries.
    pub fn replace_pop3_seen(&self, account: &AccountId, rows: &[Pop3Seen]) -> Result<()> {
        self.with_tx(|tx| {
            let existing: HashMap<String, (i64, bool)> = {
                let mut stmt = tx.prepare_cached("SELECT uidl, seen_at, deleted_on_server FROM pop3_seen WHERE account_id=?1")?;
                let mapped = stmt.query_map([&account.0], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)? != 0))))?;
                mapped.collect::<std::result::Result<_, _>>()?
            };
            let incoming: HashSet<&str> = rows.iter().map(|r| r.uidl.as_str()).collect();
            let mut delete = tx.prepare_cached("DELETE FROM pop3_seen WHERE account_id=?1 AND uidl=?2")?;
            for uidl in existing.keys() {
                if !incoming.contains(uidl.as_str()) {
                    delete.execute(params![account.0, uidl])?;
                }
            }
            let mut upsert = tx.prepare_cached(
                "INSERT INTO pop3_seen(account_id, uidl, seen_at, deleted_on_server) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(account_id, uidl) DO UPDATE SET seen_at=excluded.seen_at, deleted_on_server=excluded.deleted_on_server",
            )?;
            for r in rows {
                if existing.get(&r.uidl) != Some(&(r.seen_at, r.deleted_on_server)) {
                    upsert.execute(params![account.0, r.uidl, r.seen_at, r.deleted_on_server as i64])?;
                }
            }
            Ok(())
        })
    }

    /// Writes a consistent copy of the whole database to `path` (`VACUUM INTO`), for the
    /// "Back up mail" action. The copy is a plain SQLite file that `Store::open` reads.
    /// Writes to a sibling temporary path and renames atomically so an existing backup is
    /// never destroyed if `VACUUM INTO` fails; uses a dedicated read-only connection when
    /// file-backed so writers are not stalled.
    pub fn backup_to(&self, path: &Path) -> Result<()> {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("backup.sqlite");
        let tmp_name = format!(".{file_name}.{}.tmp", OperationId::generate());
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };
        let vacuum_result: Result<()> = match &self.path {
            Some(db_path) => {
                let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
                conn.busy_timeout(std::time::Duration::from_secs(5))?;
                conn.execute("VACUUM INTO ?1", [tmp_path.to_string_lossy().as_ref()])?;
                Ok(())
            }
            None => self.with_conn(|c| {
                c.execute("VACUUM INTO ?1", [tmp_path.to_string_lossy().as_ref()])?;
                Ok(())
            }),
        };
        if let Err(err) = vacuum_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StoreError::Invalid(format!("could not move backup into {}: {e}", path.display())));
        }
        Ok(())
    }

    // ----------------------------------------------------------------- settings

    pub fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        self.with_read(|c| {
            let raw: Option<String> = c.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).optional()?;
            Ok(match raw {
                Some(s) => match serde_json::from_str(&s) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::warn!(key, error = %e, "ignoring corrupt JSON in settings");
                        None
                    }
                },
                None => None,
            })
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.with_conn(|c| {
            c.execute("DELETE FROM settings WHERE key=?1", [key])?;
            Ok(())
        })
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO settings(key, value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, serde_json::to_string(value)?],
            )?;
            Ok(())
        })
    }

    // ------------------------------------------------------------------- search

    /// Full-text and structured filter search over downloaded mail. Returns matching message
    /// ids, best/newest first.
    pub fn search(&self, account: &AccountId, query: &str) -> Result<Vec<MessageId>> {
        self.search_at(account, query, overlook_core::time::now())
    }

    /// Deterministic version of [`Self::search`] using `now_ms` for relative date filters.
    pub fn search_at(&self, account: &AccountId, query: &str, now_ms: Timestamp) -> Result<Vec<MessageId>> {
        let parsed = overlook_core::search::parse_query(query);
        if parsed.is_empty() {
            return Ok(Vec::new());
        }
        if parsed.is_plain_positive_text_only() {
            let fts = fts_query(query);
            if fts.is_empty() {
                return Ok(Vec::new());
            }
            return self.with_read(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.id FROM messages_fts f JOIN messages m ON m.rowid = f.rowid
                     WHERE messages_fts MATCH ?1 AND m.account_id = ?2 ORDER BY rank LIMIT 500",
                )?;
                let rows = stmt.query_map(params![fts, account.0], |r| Ok(MessageId(r.get(0)?)))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            });
        }
        self.with_read(|c| {
            let owner_email: String = c
                .query_row("SELECT email FROM accounts WHERE id=?1", [&account.0], |r| r.get(0))
                .optional()?
                .unwrap_or_default();
            let Some((where_sql, bind_values)) =
                build_structured_search_sql(&account.0, &owner_email, &parsed, now_ms)
            else {
                return Ok(Vec::new());
            };
            let sql = format!(
                "SELECT m.id FROM messages m WHERE m.account_id = ?1 AND ({where_sql}) ORDER BY m.date DESC LIMIT 500"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| Ok(MessageId(r.get(0)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    pub fn search_coverage(&self, account: &AccountId) -> Result<SearchCoverage> {
        self.with_read_tx(|tx| {
            let total: i64 = tx.query_row("SELECT COUNT(*) FROM messages WHERE account_id=?1", [&account.0], |r| r.get(0))?;
            let cached: i64 = tx.query_row(
                "SELECT COUNT(*) FROM messages m JOIN message_bodies b ON b.message_id = m.id
                 WHERE m.account_id=?1 AND (b.body_text IS NOT NULL OR b.body_html IS NOT NULL)",
                [&account.0],
                |r| r.get(0),
            )?;
            Ok(SearchCoverage { messages_indexed: total as usize, messages_total: total as usize, bodies_cached: cached as usize })
        })
    }

    /// Replaces the account's contacts with the provider's list. Contacts changed on this device
    /// and not yet pushed are kept.
    pub fn replace_contacts(&self, account: &AccountId, contacts: &[Contact]) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM people WHERE account_id=?1 AND pending=0", [&account.0])?;
            let pending_ids: HashSet<String> = {
                let mut stmt = tx.prepare_cached("SELECT id FROM people WHERE account_id=?1 AND pending=1")?;
                let rows = stmt.query_map([&account.0], |r| r.get(0))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            for c in contacts {
                if pending_ids.contains(&c.id) {
                    continue; // a pending local edit wins until it is pushed
                }
                upsert_contact_tx(tx, c)?;
            }
            Ok(())
        })
    }

    pub fn contact_count(&self, account: &AccountId) -> Result<usize> {
        self.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM people WHERE account_id=?1", [&account.0], |r| r.get::<_, i64>(0))? as usize))
    }

    pub fn contacts(&self, account: &AccountId) -> Result<Vec<Contact>> {
        let mut all = self.contacts_where(account, "", &[])?;
        all.sort_by_key(|c| c.display_name().to_lowercase());
        Ok(all)
    }

    pub fn contact_by_id(&self, account: &AccountId, id: &str) -> Result<Option<Contact>> {
        Ok(self.contacts_where(account, "AND id=?2", &[id])?.into_iter().next())
    }

    /// The contact with this address, address-book entries first.
    pub fn contact(&self, account: &AccountId, email: &str) -> Result<Option<Contact>> {
        let needle = email.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        self.with_read_tx(|tx| {
            let mut primary = contacts_where_conn(tx, account, "AND email=?2 ORDER BY in_address_book DESC LIMIT 1", &[needle.as_str()])?;
            if let Some(hit) = primary.first() {
                if hit.in_address_book {
                    return Ok(primary.pop());
                }
            }
            let escaped = format!("%\"{}\"%", escape_like(&needle));
            let secondary = contacts_where_conn(tx, account, "AND lower(emails_json) LIKE ?2 ESCAPE '\\'", &[escaped.as_str()])?;
            let mut hits: Vec<Contact> = primary
                .into_iter()
                .chain(secondary.into_iter().filter(|c| c.has_email(&needle)))
                .collect();
            hits.sort_by(|a, b| b.in_address_book.cmp(&a.in_address_book));
            Ok(hits.into_iter().next())
        })
    }

    /// Contacts whose name or address starts with `prefix` (any word of the name), address
    /// book entries first.
    pub fn contacts_matching(&self, account: &AccountId, prefix: &str, limit: usize) -> Result<Vec<Contact>> {
        let needle = prefix.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let candidates = if needle.is_ascii() {
            let escaped = escape_like(&needle);
            let prefix_pat = format!("{escaped}%");
            let contains_pat = format!("%{escaped}%");
            self.with_read(|c| {
                contacts_where_conn(
                    c,
                    account,
                    "AND (email LIKE ?2 ESCAPE '\\' OR emails_json LIKE ?3 ESCAPE '\\' OR name LIKE ?3 ESCAPE '\\' OR given_name LIKE ?3 ESCAPE '\\' OR family_name LIKE ?3 ESCAPE '\\')",
                    &[prefix_pat.as_str(), contains_pat.as_str()],
                )
            })?
        } else {
            self.contacts_where(account, "", &[])?
        };
        Ok(contacts_matching(&candidates, prefix, limit))
    }

    /// Saves a contact changed on this device and queues the push.
    pub fn save_contact_locally(&self, account: &AccountId, contact: &Contact) -> Result<PendingOperation> {
        let mut c = contact.clone();
        self.with_tx(|tx| save_contact_edit_tx(tx, account, &mut c, true, None))
            .map(|op| op.expect("queued contact save"))
    }

    /// Removes a contact locally and queues its deletion.
    pub fn delete_contact_locally(&self, account: &AccountId, contact: &Contact) -> Result<PendingOperation> {
        self.with_tx(|tx| delete_contact_edit_tx(tx, account, contact, true))
            .map(|op| op.expect("queued contact deletion"))
    }

    /// The provider accepted a local change: the row takes the provider's copy (and id).
    pub fn mark_contact_synced(&self, account: &AccountId, local_id: &str, synced: &Contact) -> Result<()> {
        let mut c = synced.clone();
        c.pending = false;
        self.with_tx(|tx| {
            if local_id != c.id {
                tx.execute("DELETE FROM people WHERE account_id=?1 AND id=?2", params![account.0, local_id])?;
            }
            upsert_contact_tx(tx, &c)
        })
    }

    fn contacts_where(&self, account: &AccountId, clause: &str, args: &[&str]) -> Result<Vec<Contact>> {
        self.with_read(|c| contacts_where_conn(c, account, clause, args))
    }

    /// Addresses the user has corresponded with, most frequent first, for recipient
    /// autocomplete.
    pub fn known_recipients(&self, account: &AccountId, prefix: &str, limit: usize) -> Result<Vec<Address>> {
        self.with_read(|c| {
            let mut stmt = c.prepare_cached("SELECT from_json, to_json, cc_json FROM messages WHERE account_id=?1")?;
            let rows = stmt.query_map([&account.0], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            let needle = prefix.trim().to_ascii_lowercase();
            let mut counts: BTreeMap<String, (Address, usize)> = BTreeMap::new();
            for row in rows {
                let (from_json, to_json, cc_json) = row?;
                let from: Address = serde_json::from_str(&from_json)?;
                let to: Vec<Address> = serde_json::from_str(&to_json)?;
                let cc: Vec<Address> = serde_json::from_str(&cc_json)?;
                for a in std::iter::once(&from).chain(to.iter()).chain(cc.iter()) {
                    let key = a.email.to_ascii_lowercase();
                    let entry = counts.entry(key).or_insert_with(|| (a.clone(), 0));
                    entry.1 += 1;
                    if entry.0.name.is_none() && a.name.is_some() {
                        entry.0 = a.clone();
                    }
                }
            }
            let mut list: Vec<(Address, usize)> = counts
                .into_values()
                .filter(|(a, _)| {
                    needle.is_empty()
                        || a.email.to_ascii_lowercase().contains(&needle)
                        || a.name.as_deref().is_some_and(|n| n.to_ascii_lowercase().contains(&needle))
                })
                .collect();
            list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.email.cmp(&b.0.email)));
            Ok(list.into_iter().take(limit).map(|(a, _)| a).collect())
        })
    }
}

/// Contacts whose address or name starts with `prefix`, address book first. The window
/// runs this on the contacts it already holds; the store on a fresh read.
pub fn contacts_matching(contacts: &[Contact], prefix: &str, limit: usize) -> Vec<Contact> {
    let needle = prefix.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<Contact> = contacts
        .iter()
        .filter(|c| {
            c.emails.iter().any(|e| e.to_ascii_lowercase().starts_with(&needle))
                || c.email.to_ascii_lowercase().starts_with(&needle)
                || c.display_name().to_lowercase().split_whitespace().any(|w| w.starts_with(&needle))
                || c.display_name().to_lowercase().starts_with(&needle)
        })
        .cloned()
        .collect();
    hits.sort_by(|a, b| b.in_address_book.cmp(&a.in_address_book).then_with(|| a.name.is_none().cmp(&b.name.is_none())).then_with(|| a.display_name().cmp(&b.display_name())));
    hits.truncate(limit);
    hits
}

/// Addresses seen in `msgs` matching `prefix`, most frequent first.
pub fn known_recipients<'a>(msgs: impl IntoIterator<Item = &'a Message>, prefix: &str, limit: usize) -> Vec<Address> {
    let needle = prefix.trim().to_ascii_lowercase();
    let mut counts: BTreeMap<String, (Address, usize)> = BTreeMap::new();
    for m in msgs {
        for a in std::iter::once(&m.from).chain(m.to.iter()).chain(m.cc.iter()) {
            let key = a.email.to_ascii_lowercase();
            let entry = counts.entry(key).or_insert_with(|| (a.clone(), 0));
            entry.1 += 1;
            if entry.0.name.is_none() && a.name.is_some() {
                entry.0 = a.clone();
            }
        }
    }
    let mut list: Vec<(Address, usize)> = counts
        .into_values()
        .filter(|(a, _)| {
            needle.is_empty()
                || a.email.to_ascii_lowercase().contains(&needle)
                || a.name.as_deref().is_some_and(|n| n.to_ascii_lowercase().contains(&needle))
        })
        .collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.email.cmp(&b.0.email)));
    list.into_iter().take(limit).map(|(a, _)| a).collect()
}

// ---------------------------------------------------------------------- helpers

fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        if c == char::MAX {
            continue;
        }
        let next = if c == '\u{D7FF}' {
            '\u{E000}'
        } else {
            char::from_u32(c as u32 + 1)?
        };
        chars.push(next);
        return Some(chars.into_iter().collect());
    }
    None
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

fn labels_tx(c: &Connection, account: &AccountId) -> Result<Vec<Label>> {
    let mut stmt = c.prepare_cached("SELECT id, account_id, kind, name, provider_id, color, sort_order FROM labels WHERE account_id=?1 ORDER BY sort_order, name")?;
    let rows = stmt.query_map([&account.0], row_to_label)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn set_focus_override_and_rule_tx(
    tx: &Connection,
    account: &AccountId,
    ids: &[MessageId],
    focused: Option<bool>,
    sender: Option<&str>,
) -> Result<()> {
    ensure_owned(tx, Owned::Message, account, ids.iter().map(|i| i.0.as_str()))?;
    if !ids.is_empty() {
        let mut stmt = tx.prepare_cached("UPDATE messages SET focus_override=?2 WHERE id=?1")?;
        for id in ids {
            stmt.execute(params![id.0, focused])?;
        }
    }
    if let Some(email) = sender.map(str::to_ascii_lowercase) {
        match focused {
            Some(f) => {
                tx.execute(
                    "INSERT INTO focus_rules(account_id, email, focused) VALUES(?1,?2,?3) ON CONFLICT(account_id, email) DO UPDATE SET focused=excluded.focused",
                    params![account.0, email, f],
                )?;
            }
            None => {
                tx.execute("DELETE FROM focus_rules WHERE account_id=?1 AND email=?2", params![account.0, email])?;
            }
        }
    }
    Ok(())
}

fn focus_rules_tx(c: &Connection, account: &AccountId) -> Result<Vec<FocusRule>> {
    let mut stmt = c.prepare_cached("SELECT email, focused FROM focus_rules WHERE account_id=?1 ORDER BY email")?;
    let rows = stmt.query_map([&account.0], |r| Ok(FocusRule { email: r.get(0)?, focused: r.get(1)? }))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn pending_operations_tx(c: &Connection, account: &AccountId) -> Result<Vec<PendingOperation>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, account_id, seq, kind_json, state, attempts, last_error, created_at, updated_at FROM pending_operations
         WHERE account_id=?1 AND state != 'applied' ORDER BY seq",
    )?;
    let rows = stmt.query_map([&account.0], row_to_operation)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn pending_count_tx(c: &Connection, account: &AccountId) -> Result<usize> {
    Ok(c.query_row(
        "SELECT COUNT(*) FROM pending_operations WHERE account_id=?1 AND state != 'applied'",
        [&account.0],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

fn pending_message_ids_tx(c: &Connection, account: &AccountId) -> Result<BTreeSet<MessageId>> {
    let ops = pending_operations_tx(c, account)?;
    let mut ids = BTreeSet::new();
    for op in ops {
        ids.extend(op.kind.message_ids().iter().cloned());
    }
    Ok(ids)
}

fn contacts_where_conn(c: &Connection, account: &AccountId, clause: &str, args: &[&str]) -> Result<Vec<Contact>> {
    let sql = format!(
        "SELECT id, account_id, email, emails_json, name, given_name, family_name, phone, organization, title, notes, photo_url, in_address_book, etag, updated, pending
         FROM people WHERE account_id=?1 {clause}"
    );
    let mut stmt = c.prepare(&sql)?;
    let map = |r: &rusqlite::Row| {
        let id: String = r.get(0)?;
        let emails_json: String = r.get(3)?;
        let emails = serde_json::from_str(&emails_json).unwrap_or_else(|e| {
            tracing::warn!(contact_id = %id, error = %e, "corrupt people.emails_json");
            Vec::new()
        });
        Ok(Contact {
            id,
            account_id: AccountId(r.get(1)?),
            email: r.get(2)?,
            emails,
            name: r.get(4)?,
            given_name: r.get(5)?,
            family_name: r.get(6)?,
            phone: r.get(7)?,
            organization: r.get(8)?,
            title: r.get(9)?,
            notes: r.get(10)?,
            photo_url: r.get(11)?,
            in_address_book: r.get::<_, i64>(12)? != 0,
            etag: r.get(13)?,
            updated: r.get(14)?,
            pending: r.get::<_, i64>(15)? != 0,
        })
    };
    let rows: Vec<Contact> = match args {
        [] => stmt.query_map([&account.0], map)?.collect::<std::result::Result<Vec<_>, _>>()?,
        [a] => stmt.query_map(params![account.0, a], map)?.collect::<std::result::Result<Vec<_>, _>>()?,
        [a, b] => stmt.query_map(params![account.0, a, b], map)?.collect::<std::result::Result<Vec<_>, _>>()?,
        _ => Vec::new(),
    };
    Ok(rows)
}

fn fts_query(input: &str) -> String {
    input
        .split_whitespace()
        .map(|w| w.replace(['"', '\0'], ""))
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn fts_term_expr(term: &overlook_core::search::SearchTextTerm) -> String {
    if term.quoted {
        let clean = term.value.replace(['"', '\0'], "");
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            String::new()
        } else {
            format!("\"{trimmed}\"")
        }
    } else {
        fts_query(&term.value)
    }
}

fn resolve_person_like(pattern: &str, owner_email: &str) -> String {
    let resolved = if pattern == "me" && !owner_email.is_empty() {
        owner_email.to_ascii_lowercase()
    } else {
        pattern.to_owned()
    };
    format!("%{}%", escape_like(&resolved))
}

fn build_structured_search_sql(
    account_id: &str,
    owner_email: &str,
    parsed: &overlook_core::search::ParsedSearchQuery,
    now_ms: Timestamp,
) -> Option<(String, Vec<rusqlite::types::Value>)> {
    use overlook_core::search::{
        resolve_date_range, resolve_relative_duration_ms, HasFilter, IsFilter, SearchFilter,
    };
    use rusqlite::types::Value;

    let mut params: Vec<Value> = vec![Value::Text(account_id.to_owned())];
    let mut push_param = |v: Value| -> usize {
        params.push(v);
        params.len()
    };

    let mut branch_sqls: Vec<String> = Vec::new();
    for branch in &parsed.branches {
        if branch.is_empty() {
            continue;
        }
        let mut clauses: Vec<String> = Vec::new();
        let mut positive_fts: Vec<String> = Vec::new();
        for term in &branch.terms {
            let expr = fts_term_expr(term);
            if expr.is_empty() {
                continue;
            }
            if term.negated {
                let p = push_param(Value::Text(expr));
                clauses.push(format!(
                    "m.rowid NOT IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{p})"
                ));
            } else {
                positive_fts.push(expr);
            }
        }
        if !positive_fts.is_empty() {
            let p = push_param(Value::Text(positive_fts.join(" ")));
            clauses.push(format!(
                "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{p})"
            ));
        }

        for pred in &branch.filters {
            let inner: Option<String> = match &pred.filter {
                SearchFilter::From { pattern, .. } => {
                    let like = resolve_person_like(pattern, owner_email);
                    let p = push_param(Value::Text(like));
                    Some(format!(
                        "(lower(COALESCE(json_extract(m.from_json, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(m.from_json, '$.name'), '')) LIKE ?{p} ESCAPE '\\')"
                    ))
                }
                SearchFilter::To { pattern, .. } => {
                    let like = resolve_person_like(pattern, owner_email);
                    let p = push_param(Value::Text(like));
                    Some(format!(
                        "EXISTS (SELECT 1 FROM json_each(m.to_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\')"
                    ))
                }
                SearchFilter::Cc { pattern, .. } => {
                    let like = resolve_person_like(pattern, owner_email);
                    let p = push_param(Value::Text(like));
                    Some(format!(
                        "EXISTS (SELECT 1 FROM json_each(m.cc_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\')"
                    ))
                }
                SearchFilter::Bcc { pattern, .. } => {
                    let like = resolve_person_like(pattern, owner_email);
                    let p = push_param(Value::Text(like));
                    Some(format!(
                        "EXISTS (SELECT 1 FROM json_each(m.bcc_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\')"
                    ))
                }
                SearchFilter::Participant { pattern, .. } => {
                    let like = resolve_person_like(pattern, owner_email);
                    let p = push_param(Value::Text(like));
                    Some(format!(
                        "(lower(COALESCE(json_extract(m.from_json, '$.email'), '')) LIKE ?{p} ESCAPE '\\' \
                         OR lower(COALESCE(json_extract(m.from_json, '$.name'), '')) LIKE ?{p} ESCAPE '\\' \
                         OR EXISTS (SELECT 1 FROM json_each(m.to_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\') \
                         OR EXISTS (SELECT 1 FROM json_each(m.cc_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\') \
                         OR EXISTS (SELECT 1 FROM json_each(m.bcc_json) je WHERE lower(COALESCE(json_extract(je.value, '$.email'), '')) LIKE ?{p} ESCAPE '\\' OR lower(COALESCE(json_extract(je.value, '$.name'), '')) LIKE ?{p} ESCAPE '\\'))"
                    ))
                }
                SearchFilter::Subject { pattern, .. } => {
                    let p = push_param(Value::Text(format!("%{}%", escape_like(pattern))));
                    Some(format!("lower(m.subject) LIKE ?{p} ESCAPE '\\'"))
                }
                SearchFilter::Filename { pattern, .. } => {
                    let p = push_param(Value::Text(format!("%{}%", escape_like(pattern))));
                    Some(format!(
                        "EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id AND lower(a.filename) LIKE ?{p} ESCAPE '\\')"
                    ))
                }
                SearchFilter::Has { kind, .. } => Some(match kind {
                    HasFilter::Attachment => {
                        "EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id AND (a.content_id IS NULL OR lower(trim(CASE WHEN instr(a.mime_type, ';') > 0 THEN substr(a.mime_type, 1, instr(a.mime_type, ';') - 1) ELSE a.mime_type END)) NOT IN ('image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/bmp', 'image/avif')))".to_owned()
                    }
                    HasFilter::Star => "m.is_starred = 1".to_owned(),
                    HasFilter::Invite => "m.invitation_json IS NOT NULL".to_owned(),
                }),
                SearchFilter::Is { kind, .. } => Some(match kind {
                    IsFilter::Unread => "m.is_read = 0".to_owned(),
                    IsFilter::Read => "m.is_read = 1".to_owned(),
                    IsFilter::Starred => "m.is_starred = 1".to_owned(),
                    IsFilter::Important => "m.is_important = 1".to_owned(),
                    IsFilter::Sent => {
                        "(m.is_outgoing = 1 OR EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'sent'))"
                            .to_owned()
                    }
                    IsFilter::Snoozed => {
                        "EXISTS (SELECT 1 FROM conversation_snoozes cs WHERE cs.account_id = m.account_id AND cs.conversation_id = m.conversation_id)"
                            .to_owned()
                    }
                }),
                SearchFilter::In { mailbox, .. } => Some(match mailbox.as_str() {
                    "anywhere" | "all" => "1=1".to_owned(),
                    "starred" => "m.is_starred = 1".to_owned(),
                    "snoozed" => {
                        "EXISTS (SELECT 1 FROM conversation_snoozes cs WHERE cs.account_id = m.account_id AND cs.conversation_id = m.conversation_id)"
                            .to_owned()
                    }
                    "inbox" => {
                        "(EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'inbox') \
                         AND NOT EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'trash') \
                         AND NOT EXISTS (SELECT 1 FROM conversation_snoozes cs WHERE cs.account_id = m.account_id AND cs.conversation_id = m.conversation_id))"
                            .to_owned()
                    }
                    "sent" => {
                        "(EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'sent') \
                         AND NOT EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'trash'))"
                            .to_owned()
                    }
                    "drafts" => {
                        "(EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'drafts') \
                         AND NOT EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'trash'))"
                            .to_owned()
                    }
                    "trash" => {
                        "EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'trash')"
                            .to_owned()
                    }
                    "spam" => {
                        "EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'spam')"
                            .to_owned()
                    }
                    "archive" => {
                        "(NOT EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) IN ('trash', 'spam', 'drafts')) \
                         AND CASE \
                             WHEN EXISTS (SELECT 1 FROM labels al WHERE al.account_id = m.account_id AND lower(al.kind) = 'archive' AND al.provider_id IS NOT NULL) \
                             THEN (EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'archive' AND l.provider_id IS NOT NULL) \
                                   OR NOT EXISTS (SELECT 1 FROM message_labels ml WHERE ml.message_id = m.id)) \
                             ELSE NOT EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) IN ('inbox', 'sent')) \
                         END)"
                            .to_owned()
                    }
                    other => {
                        let p_exact = push_param(Value::Text(other.to_owned()));
                        let p_like = push_param(Value::Text(format!("%{}%", escape_like(other))));
                        format!(
                            "EXISTS (SELECT 1 FROM message_labels ml JOIN labels l ON l.id = ml.label_id WHERE ml.message_id = m.id AND lower(l.kind) = 'user' AND (lower(l.name) = ?{p_exact} OR lower(l.name) LIKE ?{p_like} ESCAPE '\\'))"
                        )
                    }
                }),
                SearchFilter::After { raw } => resolve_date_range(raw, now_ms).map(|(start, _)| {
                    let p = push_param(Value::Integer(start));
                    format!("m.date >= ?{p}")
                }),
                SearchFilter::Before { raw } => resolve_date_range(raw, now_ms).map(|(start, _)| {
                    let p = push_param(Value::Integer(start));
                    format!("m.date < ?{p}")
                }),
                SearchFilter::On { raw } => resolve_date_range(raw, now_ms).map(|(start, end)| {
                    let p_start = push_param(Value::Integer(start));
                    let p_end = push_param(Value::Integer(end));
                    format!("(m.date >= ?{p_start} AND m.date < ?{p_end})")
                }),
                SearchFilter::NewerThan { raw } => resolve_relative_duration_ms(raw).map(|dur| {
                    let p = push_param(Value::Integer(now_ms.saturating_sub(dur)));
                    format!("m.date >= ?{p}")
                }),
                SearchFilter::OlderThan { raw } => resolve_relative_duration_ms(raw).map(|dur| {
                    let p = push_param(Value::Integer(now_ms.saturating_sub(dur)));
                    format!("m.date < ?{p}")
                }),
                SearchFilter::Larger { bytes, .. } => {
                    let p = push_param(Value::Integer((*bytes).min(i64::MAX as u64) as i64));
                    Some(format!(
                        "(COALESCE((SELECT COALESCE(length(b.body_text), 0) + COALESCE(length(b.body_html), 0) FROM message_bodies b WHERE b.message_id = m.id), 0) + COALESCE((SELECT SUM(a.size_bytes) FROM attachments a WHERE a.message_id = m.id), 0)) >= ?{p}"
                    ))
                }
                SearchFilter::Smaller { bytes, .. } => {
                    let p = push_param(Value::Integer((*bytes).min(i64::MAX as u64) as i64));
                    Some(format!(
                        "(COALESCE((SELECT COALESCE(length(b.body_text), 0) + COALESCE(length(b.body_html), 0) FROM message_bodies b WHERE b.message_id = m.id), 0) + COALESCE((SELECT SUM(a.size_bytes) FROM attachments a WHERE a.message_id = m.id), 0)) <= ?{p}"
                    ))
                }
            };
            clauses.push(match inner {
                Some(sql) if pred.negated => format!("NOT ({sql})"),
                Some(sql) => sql,
                None => "0".to_owned(),
            });
        }
        if !clauses.is_empty() {
            branch_sqls.push(format!("({})", clauses.join(" AND ")));
        }
    }

    (!branch_sqls.is_empty()).then(|| (branch_sqls.join(" OR "), params))
}

fn row_to_label(r: &Row<'_>) -> rusqlite::Result<Label> {
    Ok(Label {
        id: LabelId(r.get(0)?),
        account_id: AccountId(r.get(1)?),
        kind: LabelKind::from_key(&r.get::<_, String>(2)?).unwrap_or(LabelKind::User),
        name: r.get(3)?,
        provider_id: r.get::<_, Option<String>>(4)?.map(ProviderId),
        color: r.get(5)?,
        sort_order: r.get(6)?,
    })
}

fn row_to_operation(r: &Row<'_>) -> rusqlite::Result<PendingOperation> {
    let op_id: String = r.get(0)?;
    let kind_json: String = r.get(3)?;
    let kind: OperationKind = serde_json::from_str(&kind_json).map_err(|e| {
        tracing::warn!(op_id = %op_id, error = %e, "corrupt pending_operations.kind_json");
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let state_key: String = r.get(4)?;
    let state = OperationState::from_key(&state_key).ok_or_else(|| {
        tracing::warn!(op_id = %op_id, state = %state_key, "unknown pending_operations.state");
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown operation state: {state_key}"),
            )),
        )
    })?;
    Ok(PendingOperation {
        id: OperationId(op_id),
        account_id: AccountId(r.get(1)?),
        seq: r.get(2)?,
        kind,
        state,
        attempts: r.get::<_, i64>(5)? as u32,
        last_error: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn upsert_message_tx(tx: &Connection, m: &Message) -> Result<()> {
    upsert_message_diff_tx(tx, m, None, false)
}

fn upsert_message_diff_tx(tx: &Connection, m: &Message, prev: Option<&Message>, skip_body_write: bool) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO messages(id, account_id, conversation_id, provider_id, from_json, to_json, cc_json, bcc_json, reply_to_json,
            subject, snippet, date, is_read, is_starred, is_outgoing, rfc_message_id, in_reply_to,
            category, is_important, focus_override, invitation_json, references_json)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)
         ON CONFLICT(id) DO UPDATE SET conversation_id=excluded.conversation_id, provider_id=excluded.provider_id,
            from_json=excluded.from_json, to_json=excluded.to_json, cc_json=excluded.cc_json, bcc_json=excluded.bcc_json,
            reply_to_json=excluded.reply_to_json, subject=excluded.subject, snippet=excluded.snippet,
            date=excluded.date, is_read=excluded.is_read, is_starred=excluded.is_starred, is_outgoing=excluded.is_outgoing,
            rfc_message_id=excluded.rfc_message_id, in_reply_to=excluded.in_reply_to,
            category=excluded.category, is_important=excluded.is_important, focus_override=excluded.focus_override,
            invitation_json=excluded.invitation_json, references_json=excluded.references_json",
    )?
    .execute(params![
        m.id.0,
        m.account_id.0,
        m.conversation_id.0,
        m.provider_id.as_ref().map(|p| &p.0),
        serde_json::to_string(&m.from)?,
        serde_json::to_string(&m.to)?,
        serde_json::to_string(&m.cc)?,
        serde_json::to_string(&m.bcc)?,
        m.reply_to.as_ref().map(serde_json::to_string).transpose()?,
        m.subject,
        m.snippet,
        m.date,
        m.is_read,
        m.is_starred,
        m.is_outgoing,
        m.rfc_message_id,
        m.in_reply_to,
        m.category,
        m.is_important,
        m.focus_override,
        m.invitation.as_ref().map(serde_json::to_string).transpose()?,
        if m.references.is_empty() { None } else { Some(serde_json::to_string(&m.references)?) },
    ])?;

    if !skip_body_write {
        tx.prepare_cached(
            "INSERT INTO message_bodies(message_id, body_text, body_html, search_text) VALUES(?1,?2,?3,?4)
             ON CONFLICT(message_id) DO UPDATE SET body_text=excluded.body_text, body_html=excluded.body_html, search_text=excluded.search_text",
        )?
        .execute(params![m.id.0, m.body.text, m.body.html, search_text(m)])?;
    }

    if prev.is_none_or(|p| p.references != m.references) {
        tx.prepare_cached("DELETE FROM message_references WHERE message_id=?1")?
            .execute([&m.id.0])?;
        if !m.references.is_empty() {
            let mut ref_stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO message_references(account_id, rfc_id, message_id) VALUES(?1,?2,?3)",
            )?;
            for rfc_id in &m.references {
                ref_stmt.execute(params![m.account_id.0, rfc_id, m.id.0])?;
            }
        }
    }

    if prev.is_none_or(|p| p.label_ids != m.label_ids) {
        tx.prepare_cached("DELETE FROM message_labels WHERE message_id=?1")?
            .execute([&m.id.0])?;
        if !m.label_ids.is_empty() {
            let mut label_stmt = tx.prepare_cached("INSERT INTO message_labels(message_id, label_id) VALUES(?1,?2)")?;
            for label in &m.label_ids {
                label_stmt.execute(params![m.id.0, label.0])?;
            }
        }
    }

    if prev.is_none_or(|p| p.read_receipt != m.read_receipt) {
        tx.prepare_cached("DELETE FROM message_read_receipts WHERE message_id=?1")?
            .execute([&m.id.0])?;
        if let Some(receipt) = &m.read_receipt {
            tx.prepare_cached(
                "INSERT INTO message_read_receipts(message_id, receipt_json, original_message_id) VALUES(?1,?2,?3)",
            )?
            .execute(params![
                m.id.0,
                serde_json::to_string(receipt)?,
                receipt.original_message_id.as_deref(),
            ])?;
        }
    }

    if prev.is_none_or(|p| p.attachments != m.attachments) {
        tx.prepare_cached("DELETE FROM attachments WHERE message_id=?1")?
            .execute([&m.id.0])?;
        if !m.attachments.is_empty() {
            let mut att_stmt = tx.prepare_cached(
                "INSERT INTO attachments(id, message_id, filename, mime_type, size_bytes, local_path, provider_id, content_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?;
            for a in &m.attachments {
                att_stmt.execute(params![
                    a.id.0,
                    m.id.0,
                    a.filename,
                    a.mime_type,
                    a.size_bytes as i64,
                    a.local_path,
                    a.provider_id.as_ref().map(|p| &p.0),
                    a.content_id
                ])?;
            }
        }
    }
    Ok(())
}

fn save_contact_edit_tx(tx: &Connection, account: &AccountId, contact: &mut Contact, queue: bool, target_book: Option<&str>) -> Result<Option<PendingOperation>> {
    ensure_same_account(&contact.account_id, account, "contact")?;
    let ts = now();
    let prev_updated: Option<Timestamp> = tx
        .query_row("SELECT updated FROM people WHERE account_id=?1 AND id=?2", params![account.0, contact.id], |r| r.get(0))
        .optional()?;
    // An edit must advance even if the clock hasn't moved past an in-flight sync's sent marker.
    contact.updated = prev_updated.map_or(ts, |prev| ts.max(prev + 1));
    contact.pending = queue;
    upsert_contact_tx(tx, contact)?;
    tx.prepare_cached("UPDATE people SET edit_revision = edit_revision + 1 WHERE account_id=?1 AND id=?2")?
        .execute(params![account.0, contact.id])?;
    if !queue {
        return Ok(None);
    }
    let contact_id = contact.id.clone();
    let kind = if contact_id.starts_with("local:") {
        let target_book = contact_cards::contact_create_target(tx, account, &contact_id)?
            .or_else(|| target_book.map(str::to_owned));
        OperationKind::CreateContact { contact_id, target_book }
    } else {
        OperationKind::UpdateContact { contact_id }
    };
    Ok(Some(insert_operation_tx(tx, account, kind, ts)?))
}

fn delete_contact_edit_tx(tx: &Connection, account: &AccountId, contact: &Contact, queue: bool) -> Result<Option<PendingOperation>> {
    ensure_same_account(&contact.account_id, account, "contact")?;
    tx.execute("DELETE FROM people WHERE account_id=?1 AND id=?2", params![account.0, contact.id])?;
    if !queue {
        return Ok(None);
    }
    let contact_id = contact.id.clone();
    let resource_name = (!contact_id.starts_with("local:")).then(|| contact_id.clone());
    let kind = OperationKind::DeleteContact { contact_id, resource_name };
    Ok(Some(insert_operation_tx(tx, account, kind, now())?))
}

fn upsert_contact_tx(tx: &Connection, c: &Contact) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO people(id, account_id, email, emails_json, name, given_name, family_name, phone, organization, title, notes, photo_url, in_address_book, etag, updated, pending)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
         ON CONFLICT(account_id, id) DO UPDATE SET email=excluded.email, emails_json=excluded.emails_json, name=excluded.name, given_name=excluded.given_name,
            family_name=excluded.family_name, phone=excluded.phone, organization=excluded.organization, title=excluded.title, notes=excluded.notes,
            photo_url=excluded.photo_url, in_address_book=excluded.in_address_book, etag=excluded.etag, updated=excluded.updated, pending=excluded.pending",
    )?
    .execute(params![
        c.id,
        c.account_id.0,
        c.email.to_ascii_lowercase(),
        serde_json::to_string(&c.emails)?,
        c.name,
        c.given_name,
        c.family_name,
        c.phone,
        c.organization,
        c.title,
        c.notes,
        c.photo_url,
        c.in_address_book as i64,
        c.etag,
        c.updated,
        c.pending as i64,
    ])?;
    Ok(())
}

fn upsert_event_tx(tx: &Connection, e: &Event) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO events(id, account_id, calendar_id, provider_id, ical_uid, summary, description, location, start, end, all_day, status,
            organizer_json, attendees_json, html_link, conference_url, recurring_event_id, updated, event_type, color, reminders_json, original_start, wants_conference)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)
         ON CONFLICT(id) DO UPDATE SET calendar_id=excluded.calendar_id, provider_id=excluded.provider_id, ical_uid=excluded.ical_uid,
            summary=excluded.summary, description=excluded.description, location=excluded.location, start=excluded.start, end=excluded.end,
            all_day=excluded.all_day, status=excluded.status, organizer_json=excluded.organizer_json, attendees_json=excluded.attendees_json,
            html_link=excluded.html_link, conference_url=excluded.conference_url, recurring_event_id=excluded.recurring_event_id, updated=excluded.updated,
            event_type=excluded.event_type, color=excluded.color, reminders_json=excluded.reminders_json,
            original_start=excluded.original_start, wants_conference=excluded.wants_conference",
    )?
    .execute(params![
        e.id.0,
        e.account_id.0,
        e.calendar_id.0,
        e.provider_id.as_ref().map(|p| &p.0),
        e.ical_uid,
        e.summary,
        e.description,
        e.location,
        e.start,
        e.end,
        e.all_day,
        serde_json::to_string(&e.status)?.trim_matches('"').to_owned(),
        e.organizer.as_ref().map(serde_json::to_string).transpose()?,
        serde_json::to_string(&e.attendees)?,
        e.html_link,
        e.conference_url,
        e.recurring_event_id,
        e.updated,
        e.event_type,
        e.color,
        e.reminders.as_ref().map(serde_json::to_string).transpose()?,
        e.original_start,
        e.wants_conference,
    ])?;
    Ok(())
}

fn load_events(c: &Connection, clause: &str, args: impl rusqlite::Params) -> Result<Vec<Event>> {
    let sql = format!(
        "SELECT e.id, e.account_id, e.calendar_id, e.provider_id, e.ical_uid, e.summary, e.description, e.location, e.start, e.end, e.all_day, e.status,
                e.organizer_json, e.attendees_json, e.html_link, e.conference_url, e.recurring_event_id, e.updated, e.event_type, e.color, e.reminders_json,
                e.original_start, e.wants_conference,
                EXISTS(SELECT 1 FROM caldav_event_resources m JOIN caldav_outbox o ON o.calendar_id=m.calendar_id AND o.href=m.href WHERE m.event_id=e.id)
                FROM events e {clause}"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(args, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, bool>(10)?,
            r.get::<_, String>(11)?,
            r.get::<_, Option<String>>(12)?,
            r.get::<_, String>(13)?,
            r.get::<_, Option<String>>(14)?,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, Option<String>>(16)?,
            r.get::<_, i64>(17)?,
            r.get::<_, Option<String>>(18)?,
            r.get::<_, Option<String>>(19)?,
            r.get::<_, Option<String>>(20)?,
            (r.get::<_, Option<i64>>(21)?, r.get::<_, i64>(22)? != 0, r.get::<_, bool>(23)?),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, account, calendar, provider, ical, summary, description, location, start, end, all_day, status, organizer, attendees, link, conf, recurring, updated, event_type, color, reminders, (original_start, wants_conference, pending)) = row?;
        out.push(Event {
            id: EventId(id),
            account_id: AccountId(account),
            calendar_id: CalendarId(calendar),
            provider_id: provider.map(ProviderId),
            ical_uid: ical,
            summary,
            description,
            location,
            start,
            end,
            all_day,
            status: serde_json::from_str(&format!("\"{status}\"")).unwrap_or_default(),
            organizer: organizer.as_deref().map(serde_json::from_str).transpose()?,
            attendees: serde_json::from_str(&attendees)?,
            html_link: link,
            conference_url: conf,
            recurring_event_id: recurring,
            updated,
            event_type,
            color,
            reminders: reminders.as_deref().map(serde_json::from_str).transpose()?,
            original_start,
            wants_conference,
            pending,
        });
    }
    Ok(out)
}

fn search_text(m: &Message) -> String {
    let body = match (&m.body.text, &m.body.html) {
        (Some(t), _) => t.clone(),
        (None, Some(h)) => html_to_text(h),
        (None, None) => m.snippet.clone(),
    };
    let people: Vec<String> = std::iter::once(&m.from)
        .chain(m.to.iter())
        .chain(m.cc.iter())
        .map(|a| format!("{} {}", a.display_name(), a.email))
        .collect();
    format!("{}\n{}", people.join(" "), body)
}

fn load_messages(c: &Connection, where_clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Message>> {
    load_messages_with(c, where_clause, args, true)
}

/// Loads messages with labels and attachments; `bodies: false` leaves the bodies empty
/// and touches only `messages` (zero `message_bodies` / overflow-page reads).
fn load_messages_with(c: &Connection, where_clause: &str, args: &[&dyn rusqlite::ToSql], bodies: bool) -> Result<Vec<Message>> {
    let (body_columns, body_join) = if bodies {
        ("b.body_text, b.body_html", "LEFT JOIN message_bodies b ON b.message_id = m.id")
    } else {
        ("NULL, NULL", "")
    };
    let sql = format!(
        "SELECT m.id, m.account_id, m.conversation_id, m.provider_id, m.from_json, m.to_json, m.cc_json, m.bcc_json, m.reply_to_json,
                m.subject, m.snippet, {body_columns}, m.date, m.is_read, m.is_starred, m.is_outgoing, m.rfc_message_id, m.in_reply_to,
                m.category, m.is_important, m.focus_override, m.invitation_json, m.references_json, rr.receipt_json
         FROM messages m {body_join}
         LEFT JOIN message_read_receipts rr ON rr.message_id = m.id
         {where_clause} ORDER BY m.date DESC"
    );
    let mut stmt = c.prepare(&sql)?;
    let mut messages: Vec<Message> = stmt
        .query_map(args, |r| {
            let parse = |i: usize| -> rusqlite::Result<String> { r.get(i) };
            Ok(RawMessage {
                id: parse(0)?,
                account_id: parse(1)?,
                conversation_id: parse(2)?,
                provider_id: r.get(3)?,
                from_json: parse(4)?,
                to_json: parse(5)?,
                cc_json: parse(6)?,
                bcc_json: parse(7)?,
                reply_to_json: r.get(8)?,
                subject: parse(9)?,
                snippet: parse(10)?,
                body_text: r.get(11)?,
                body_html: r.get(12)?,
                date: r.get(13)?,
                is_read: r.get(14)?,
                is_starred: r.get(15)?,
                is_outgoing: r.get(16)?,
                rfc_message_id: r.get(17)?,
                in_reply_to: r.get(18)?,
                references_json: r.get(23)?,
                category: r.get(19)?,
                is_important: r.get(20)?,
                focus_override: r.get(21)?,
                invitation_json: r.get(22)?,
                read_receipt_json: r.get(24)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(RawMessage::into_message)
        .collect::<Result<Vec<_>>>()?;

    if messages.is_empty() {
        return Ok(messages);
    }
    // Labels and attachments in two passes to avoid N+1 queries.
    let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
    for (i, m) in messages.iter().enumerate() {
        by_id.insert(m.id.0.clone(), i);
    }
    // Labels and attachments of the same messages only, not of the whole database.
    let mut stmt = c.prepare(&format!("SELECT ml.message_id, ml.label_id FROM message_labels ml JOIN messages m ON m.id = ml.message_id {where_clause}"))?;
    for row in stmt.query_map(args, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (mid, lid) = row?;
        if let Some(&i) = by_id.get(&mid) {
            messages[i].label_ids.insert(LabelId(lid));
        }
    }
    let mut stmt = c.prepare(&format!(
        "SELECT a.id, a.message_id, a.filename, a.mime_type, a.size_bytes, a.local_path, a.provider_id, a.content_id
         FROM attachments a JOIN messages m ON m.id = a.message_id {where_clause} ORDER BY a.rowid"
    ))?;
    for row in stmt.query_map(args, |r| {
        Ok(Attachment {
            id: AttachmentId(r.get(0)?),
            message_id: MessageId(r.get(1)?),
            filename: r.get(2)?,
            mime_type: r.get(3)?,
            size_bytes: r.get::<_, i64>(4)? as u64,
            local_path: r.get(5)?,
            provider_id: r.get::<_, Option<String>>(6)?.map(ProviderId),
            content_id: r.get(7)?,
        })
    })? {
        let a = row?;
        if let Some(&i) = by_id.get(&a.message_id.0) {
            messages[i].attachments.push(a);
        }
    }
    Ok(messages)
}

struct RawMessage {
    id: String,
    account_id: String,
    conversation_id: String,
    provider_id: Option<String>,
    from_json: String,
    to_json: String,
    cc_json: String,
    bcc_json: String,
    reply_to_json: Option<String>,
    subject: String,
    snippet: String,
    body_text: Option<String>,
    body_html: Option<String>,
    date: i64,
    is_read: bool,
    is_starred: bool,
    is_outgoing: bool,
    rfc_message_id: Option<String>,
    in_reply_to: Option<String>,
    references_json: Option<String>,
    category: Option<String>,
    is_important: bool,
    focus_override: Option<bool>,
    invitation_json: Option<String>,
    read_receipt_json: Option<String>,
}

impl RawMessage {
    fn into_message(self) -> Result<Message> {
        let references = self
            .references_json
            .as_deref()
            .and_then(|j| match serde_json::from_str(j) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!(message_id = %self.id, error = %e, "corrupt messages.references_json");
                    None
                }
            })
            .unwrap_or_default();
        let invitation = self.invitation_json.as_deref().and_then(|j| match serde_json::from_str(j) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(message_id = %self.id, error = %e, "corrupt messages.invitation_json");
                None
            }
        });
        let read_receipt = self.read_receipt_json.as_deref().and_then(|j| match serde_json::from_str(j) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(message_id = %self.id, error = %e, "corrupt message_read_receipts.receipt_json");
                None
            }
        });
        Ok(Message {
            id: MessageId(self.id),
            account_id: AccountId(self.account_id),
            conversation_id: ConversationId(self.conversation_id),
            provider_id: self.provider_id.map(ProviderId),
            from: serde_json::from_str(&self.from_json)?,
            to: serde_json::from_str(&self.to_json)?,
            cc: serde_json::from_str(&self.cc_json)?,
            bcc: serde_json::from_str(&self.bcc_json)?,
            reply_to: self.reply_to_json.as_deref().map(serde_json::from_str).transpose()?,
            subject: self.subject,
            snippet: self.snippet,
            body: Body { text: self.body_text, html: self.body_html },
            date: self.date,
            is_read: self.is_read,
            is_starred: self.is_starred,
            is_outgoing: self.is_outgoing,
            label_ids: BTreeSet::new(),
            attachments: Vec::new(),
            rfc_message_id: self.rfc_message_id,
            in_reply_to: self.in_reply_to,
            references,
            category: self.category,
            is_important: self.is_important,
            focus_override: self.focus_override,
            invitation,
            read_receipt,
        })
    }
}

fn apply_queued_change_tx(tx: &Connection, account: &AccountId, change: LocalChange, ts: Timestamp) -> Result<PendingOperation> {
    // A permanent delete removes the rows, so read their provider ids first.
    let provider_ids = match &change {
        LocalChange::DeleteForever { message_ids, .. } => {
            ensure_owned(tx, Owned::Message, account, message_ids.iter().map(|i| i.0.as_str()))?;
            let mut out = Vec::new();
            for id in message_ids {
                let pid: Option<String> = tx.query_row("SELECT provider_id FROM messages WHERE id=?1", [&id.0], |r| r.get(0)).optional()?.flatten();
                out.extend(pid.map(ProviderId));
            }
            Some(out)
        }
        _ => None,
    };
    apply_change_tx(tx, account, &change)?;
    let mut kind = change.into_operation();
    if let (OperationKind::DeleteForever { provider_ids: slot, .. }, Some(ids)) = (&mut kind, provider_ids) {
        *slot = ids;
    }
    insert_operation_tx(tx, account, kind, ts)
}

fn apply_change_tx(tx: &Connection, account: &AccountId, change: &LocalChange) -> Result<()> {
    // Object-level authorization: every message and label the change names must be this
    // account's, before anything is written.
    ensure_owned(tx, Owned::Message, account, change.message_ids().iter().map(|i| i.0.as_str()))?;
    if let LocalChange::AddLabel { label_id, .. } | LocalChange::RemoveLabel { label_id, .. } = change {
        ensure_owned(tx, Owned::Label, account, [label_id.0.as_str()])?;
    }
    let label_id_of = |kind: LabelKind| -> Result<LabelId> {
        tx.query_row(
            "SELECT id FROM labels WHERE account_id=?1 AND kind=?2 LIMIT 1",
            params![account.0, kind.as_key()],
            |r| Ok(LabelId(r.get(0)?)),
        )
        .optional()?
        .ok_or_else(|| StoreError::Invalid(format!("account has no {} label", kind.as_key())))
    };
    let add_label = |ids: &[MessageId], label: &LabelId| -> Result<()> {
        let mut stmt = tx.prepare_cached("INSERT OR IGNORE INTO message_labels(message_id, label_id) VALUES(?1,?2)")?;
        for id in ids {
            stmt.execute(params![id.0, label.0])?;
        }
        Ok(())
    };
    let remove_label = |ids: &[MessageId], label: &LabelId| -> Result<()> {
        let mut stmt = tx.prepare_cached("DELETE FROM message_labels WHERE message_id=?1 AND label_id=?2")?;
        for id in ids {
            stmt.execute(params![id.0, label.0])?;
        }
        Ok(())
    };
    match change {
        LocalChange::SetRead { message_ids, read } => {
            let mut stmt = tx.prepare_cached("UPDATE messages SET is_read=?2 WHERE id=?1")?;
            for id in message_ids {
                stmt.execute(params![id.0, read])?;
            }
        }
        LocalChange::SetStarred { message_ids, starred } => {
            let mut stmt = tx.prepare_cached("UPDATE messages SET is_starred=?2 WHERE id=?1")?;
            for id in message_ids {
                stmt.execute(params![id.0, starred])?;
            }
        }
        LocalChange::AddLabel { message_ids, label_id } => {
            add_label(message_ids, label_id)?;
            let kind: Option<String> = tx
                .prepare_cached("SELECT kind FROM labels WHERE id=?1")?
                .query_row([&label_id.0], |r| r.get(0))
                .optional()?;
            if matches!(
                kind.as_deref().and_then(LabelKind::from_key),
                Some(LabelKind::Trash | LabelKind::Spam)
            ) {
                snooze::clear_snoozes_for_messages_tx(tx, account, message_ids)?;
            }
        }
        LocalChange::RemoveLabel { message_ids, label_id } => {
            remove_label(message_ids, label_id)?;
            let kind: Option<String> = tx
                .prepare_cached("SELECT kind FROM labels WHERE id=?1")?
                .query_row([&label_id.0], |r| r.get(0))
                .optional()?;
            if kind.as_deref().and_then(LabelKind::from_key) == Some(LabelKind::Inbox) {
                let convs = snooze::conversation_ids_for_messages_tx(tx, account, message_ids)?;
                snooze::clear_snoozes_without_inbox_tx(tx, account, &convs)?;
            }
        }
        LocalChange::Archive { message_ids } => {
            remove_label(message_ids, &label_id_of(LabelKind::Inbox)?)?;
            snooze::clear_snoozes_for_messages_tx(tx, account, message_ids)?;
        }
        LocalChange::Trash { message_ids } => {
            let trash = label_id_of(LabelKind::Trash)?;
            let inbox = label_id_of(LabelKind::Inbox)?;
            remove_label(message_ids, &inbox)?;
            add_label(message_ids, &trash)?;
            snooze::clear_snoozes_for_messages_tx(tx, account, message_ids)?;
        }
        LocalChange::Untrash { message_ids } => {
            let trash = label_id_of(LabelKind::Trash)?;
            let inbox = label_id_of(LabelKind::Inbox)?;
            remove_label(message_ids, &trash)?;
            add_label(message_ids, &inbox)?;
        }
        LocalChange::DeleteForever { message_ids, .. } => {
            snooze::clear_snoozes_for_messages_tx(tx, account, message_ids)?;
            let mut stmt = tx.prepare_cached("DELETE FROM messages WHERE id=?1")?;
            for id in message_ids {
                stmt.execute([&id.0])?;
            }
        }
    }
    Ok(())
}

fn insert_operation_tx(tx: &Connection, account: &AccountId, kind: OperationKind, ts: Timestamp) -> Result<PendingOperation> {
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM pending_operations WHERE account_id=?1",
        [&account.0],
        |r| r.get(0),
    )?;
    // Offline folders live only here: their changes are complete once written, and nothing
    // is ever replayed to a server.
    let provider: Option<String> = tx.query_row("SELECT provider FROM accounts WHERE id=?1", [&account.0], |r| r.get(0)).optional()?;
    let local = provider.as_deref() == Some(ProviderKind::Local.as_key());
    let op = PendingOperation {
        id: OperationId::generate(),
        account_id: account.clone(),
        seq,
        kind,
        state: if local { OperationState::Applied } else { OperationState::Pending },
        attempts: 0,
        last_error: None,
        created_at: ts,
        updated_at: ts,
    };
    tx.execute(
        "INSERT INTO pending_operations(id, account_id, seq, kind_json, state, attempts, last_error, created_at, updated_at)
         VALUES(?1,?2,?3,?4,?5,0,NULL,?6,?6)",
        params![op.id.0, op.account_id.0, op.seq, serde_json::to_string(&op.kind)?, op.state.as_key(), ts],
    )?;
    Ok(op)
}

fn delete_draft_tx(tx: &Connection, account: &AccountId, id: &DraftId) -> Result<()> {
    ensure_owned(tx, Owned::Draft, account, [id.0.as_str()])?;
    // Retain the draft_sync row so reconciliation can remove a provider copy.
    tx.execute("DELETE FROM drafts WHERE id=?1", [&id.0])?;
    // Any unsent / failed / uncertain send for this draft is cancelled with it.
    tx.execute(
        "DELETE FROM pending_operations
         WHERE account_id=?1 AND state IN ('pending','failed','uncertain')
           AND json_valid(kind_json)
           AND json_extract(kind_json,'$.op')='send-draft'
           AND json_extract(kind_json,'$.draft_id')=?2",
        params![account.0, id.0],
    )?;
    Ok(())
}

fn active_send_operations_tx(tx: &Connection, account: &AccountId, draft_id: &DraftId) -> Result<Vec<(OperationId, String)>> {
    let mut stmt = tx.prepare_cached(
        "SELECT id, state FROM pending_operations
         WHERE account_id=?1 AND state!='applied' AND json_valid(kind_json)
           AND json_extract(kind_json,'$.op')='send-draft'
           AND json_extract(kind_json,'$.draft_id')=?2 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![account.0, draft_id.0], |r| Ok((OperationId(r.get(0)?), r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn queue_send_tx(tx: &Connection, draft: &Draft) -> Result<(Draft, PendingOperation)> {
    draft.validate_for_send().map_err(|e| StoreError::Invalid(e.to_string()))?;
    ensure_owned(tx, Owned::Draft, &draft.account_id, [draft.id.as_str()])?;
    let current = load_drafts(tx, "WHERE d.id=?1", params![draft.id.0])?.pop();
    if draft.state != DraftState::Editing
        || current.is_some_and(|saved| saved.state != DraftState::Editing)
        || !active_send_operations_tx(tx, &draft.account_id, &draft.id)?.is_empty()
    {
        return Err(StoreError::Invalid("Only an editing draft can be queued for sending.".into()));
    }

    let ts = now();
    let mut queued = draft.clone();
    queued.state = DraftState::Queued;
    queued.updated_at = ts;
    save_draft_tx(tx, &queued)?;
    let operation = insert_operation_tx(tx, &draft.account_id, OperationKind::SendDraft { draft_id: draft.id.clone() }, ts)?;
    Ok((queued, operation))
}

fn cancel_send_tx(tx: &Connection, mut draft: Draft, allow_failed: bool) -> Result<(Draft, Option<OperationId>)> {
    let cancellable_state = draft.state == DraftState::Queued || (allow_failed && matches!(draft.state, DraftState::Failed(_)));
    let operations = active_send_operations_tx(tx, &draft.account_id, &draft.id)?;
    if !cancellable_state
        || (!allow_failed && operations.is_empty())
        || operations.iter().any(|(_, state)| state != "pending" && !(allow_failed && state == "failed"))
    {
        return Err(StoreError::Invalid("This message is no longer queued for cancellation.".into()));
    }

    draft.state = DraftState::Editing;
    draft.updated_at = now();
    set_draft_state_tx(tx, &draft.id, &draft.state, draft.updated_at)?;
    for (id, _) in &operations {
        tx.execute("DELETE FROM pending_operations WHERE id=?1", [&id.0])?;
    }
    Ok((draft, operations.into_iter().next().map(|(id, _)| id)))
}

fn set_draft_state_tx(tx: &Connection, id: &DraftId, state: &DraftState, at: Timestamp) -> Result<()> {
    tx.execute(
        "UPDATE drafts SET state_json=?2, updated_at=?3 WHERE id=?1",
        params![id.0, serde_json::to_string(state)?, at],
    )?;
    Ok(())
}

fn save_draft_tx(tx: &Connection, d: &Draft) -> Result<()> {
    // A draft is saved under its own account; an id already used by another account's
    // draft is refused rather than overwritten.
    ensure_owned(tx, Owned::Draft, &d.account_id, [d.id.0.as_str()])?;
    let owner: Option<String> = tx.query_row("SELECT account_id FROM draft_sync WHERE draft_id=?1", [&d.id.0], |r| r.get(0)).optional()?;
    if owner.is_some_and(|owner| owner != d.account_id.0) { return Err(StoreError::NotOwned("draft")); }
    tx.execute("INSERT OR IGNORE INTO draft_sync(draft_id, account_id) SELECT ?1,?2 FROM accounts WHERE id=?2 AND provider IN ('gmail','imap')", params![d.id.0, d.account_id.0])?;
    let remote: Option<String> = tx.query_row("SELECT remote_json FROM draft_sync WHERE draft_id=?1", [&d.id.0], |r| r.get(0)).optional()?.flatten();
    let remote: Option<RemoteDraft> = remote.as_deref().map(serde_json::from_str).transpose()?;
    // Its conversation and the message it replies to must be the same account's.
    ensure_owned(tx, Owned::Message, &d.account_id, d.in_reply_to.iter().map(|m| m.0.as_str()))?;
    tx.execute(
        "INSERT INTO drafts(id, account_id, kind, conversation_id, in_reply_to, to_json, cc_json, bcc_json, subject, body_text, body_html,
            state_json, created_at, updated_at, provider_id, include_quote)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
         ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, conversation_id=excluded.conversation_id, in_reply_to=excluded.in_reply_to,
            to_json=excluded.to_json, cc_json=excluded.cc_json, bcc_json=excluded.bcc_json, subject=excluded.subject,
            body_text=excluded.body_text, body_html=excluded.body_html, state_json=excluded.state_json,
            updated_at=excluded.updated_at, provider_id=excluded.provider_id, include_quote=excluded.include_quote",
        params![
            d.id.0,
            d.account_id.0,
            d.kind.as_key(),
            d.conversation_id.as_ref().map(|c| &c.0),
            d.in_reply_to.as_ref().map(|m| &m.0),
            serde_json::to_string(&d.to)?,
            serde_json::to_string(&d.cc)?,
            serde_json::to_string(&d.bcc)?,
            d.subject,
            d.body_text,
            d.body_html,
            serde_json::to_string(&d.state)?,
            d.created_at,
            d.updated_at,
            remote.as_ref().map(|r| &r.id.0).or_else(|| d.provider_id.as_ref().map(|p| &p.0)),
            d.include_quote as i64,
        ],
    )?;
    tx.execute("DELETE FROM draft_imports WHERE draft_id=?1", [&d.id.0])?;
    if let Some(imported) = &d.imported {
        tx.execute("INSERT INTO draft_imports(draft_id,source_json) VALUES(?1,?2)", params![d.id.0, serde_json::to_string(imported)?])?;
    }
    tx.execute("DELETE FROM draft_signatures WHERE draft_id=?1", [&d.id.0])?;
    if let Some(html) = &d.signature_html {
        tx.execute("INSERT INTO draft_signatures(draft_id, signature_id, html) VALUES(?1,?2,?3)", params![d.id.0, d.signature_id, html])?;
    }
    tx.execute("DELETE FROM draft_read_receipts WHERE draft_id=?1", [&d.id.0])?;
    if d.request_read_receipt {
        tx.execute("INSERT INTO draft_read_receipts(draft_id, request_read_receipt) VALUES(?1, 1)", [&d.id.0])?;
    }
    tx.execute("DELETE FROM draft_attachments WHERE draft_id=?1", [&d.id.0])?;
    for a in &d.attachments {
        tx.execute(
            "INSERT INTO draft_attachments(id, draft_id, filename, mime_type, size_bytes, local_path, content_id) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![a.id.0, d.id.0, a.filename, a.mime_type, a.size_bytes as i64, a.local_path, a.content_id],
        )?;
    }
    Ok(())
}

fn load_drafts(c: &Connection, where_clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Draft>> {
    let sql = format!(
        "SELECT d.id, d.account_id, d.kind, d.conversation_id, d.in_reply_to, d.to_json, d.cc_json, d.bcc_json, d.subject, d.body_text,
                d.body_html, d.state_json, d.created_at, d.updated_at, d.provider_id, d.include_quote, i.source_json, s.signature_id, s.html,
                COALESCE(rr.request_read_receipt, 0)
         FROM drafts d
         LEFT JOIN draft_imports i ON i.draft_id=d.id
         LEFT JOIN draft_signatures s ON s.draft_id=d.id
         LEFT JOIN draft_read_receipts rr ON rr.draft_id=d.id
         {where_clause}"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(args, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, String>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, Option<String>>(14)?,
            r.get::<_, i64>(15)? != 0,
            r.get::<_, Option<String>>(16)?,
            (
                r.get::<_, Option<String>>(17)?,
                r.get::<_, Option<String>>(18)?,
                r.get::<_, i64>(19)? != 0,
            ),
        ))
    })?;
    let mut drafts = Vec::new();
    for row in rows {
        let (id, account_id, kind, conv, reply, to, cc, bcc, subject, body_text, body_html, state, created, updated, provider, include_quote, imported, (signature_id, signature_html, request_read_receipt)) = row?;
        drafts.push(Draft {
            id: DraftId(id),
            account_id: AccountId(account_id),
            kind: DraftKind::from_key(&kind).unwrap_or(DraftKind::New),
            conversation_id: conv.map(ConversationId),
            in_reply_to: reply.map(MessageId),
            to: serde_json::from_str(&to)?,
            cc: serde_json::from_str(&cc)?,
            bcc: serde_json::from_str(&bcc)?,
            subject,
            body_text,
            body_html,
            imported: imported.as_deref().map(serde_json::from_str).transpose()?,
            include_quote,
            request_read_receipt,
            signature_id,
            signature_html,
            attachments: Vec::new(),
            state: serde_json::from_str(&state)?,
            created_at: created,
            updated_at: updated,
            provider_id: provider.map(ProviderId),
        });
    }
    if drafts.is_empty() {
        return Ok(drafts);
    }
    let by_id: HashMap<String, usize> = drafts.iter().enumerate().map(|(i, d)| (d.id.0.clone(), i)).collect();
    let att_sql = format!(
        "SELECT da.id, da.draft_id, da.filename, da.mime_type, da.size_bytes, da.local_path, da.content_id
         FROM draft_attachments da JOIN drafts d ON d.id = da.draft_id {where_clause} ORDER BY da.rowid"
    );
    let mut stmt = c.prepare(&att_sql)?;
    for row in stmt.query_map(args, |r| {
        Ok((
            r.get::<_, String>(1)?,
            DraftAttachment {
                id: AttachmentId(r.get(0)?),
                filename: r.get(2)?,
                mime_type: r.get(3)?,
                size_bytes: r.get::<_, i64>(4)? as u64,
                local_path: r.get(5)?,
                content_id: r.get(6)?,
            },
        ))
    })? {
        let (draft_id, att) = row?;
        if let Some(&i) = by_id.get(&draft_id) {
            drafts[i].attachments.push(att);
        }
    }
    Ok(drafts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            id: AccountId::from("acct-1"),
            provider: ProviderKind::Sample,
            display_name: "Jason".into(),
            email: "jason@example.com".into(),
            created_at: 1,
        }
    }

    fn label(kind: LabelKind, name: &str) -> Label {
        Label {
            id: LabelId::from(format!("label-{}", kind.as_key()).as_str()),
            account_id: AccountId::from("acct-1"),
            kind,
            name: name.into(),
            provider_id: None,
            color: None,
            sort_order: 0,
        }
    }

    fn message(id: &str, subject: &str, body: &str, labels: &[&str]) -> Message {
        Message {
            id: MessageId::from(id),
            account_id: AccountId::from("acct-1"),
            conversation_id: ConversationId::from(format!("conv-{id}").as_str()),
            provider_id: None,
            from: Address::named("Maya Chen", "maya@northstar.example"),
            to: vec![Address::named("Jason", "jason@example.com")],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: subject.into(),
            snippet: body.chars().take(40).collect(),
            body: Body { text: Some(body.into()), html: None },
            date: 1_000_000,
            is_read: false,
            is_starred: false,
            is_outgoing: false,
            label_ids: labels.iter().map(|l| LabelId::from(*l)).collect(),
            attachments: vec![],
            rfc_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        }
    }

    fn seeded(store: &Store) {
        store.upsert_account(&account()).unwrap();
        for (kind, name) in [
            (LabelKind::Inbox, "Inbox"),
            (LabelKind::Sent, "Sent"),
            (LabelKind::Trash, "Trash"),
            (LabelKind::User, "Projects"),
        ] {
            store.upsert_label(&label(kind, name)).unwrap();
        }
        store
            .upsert_messages(&[
                message("m1", "Launch creative — final review", "The updated launch materials are ready.", &["label-inbox", "label-user"]),
                message("m2", "Saturday plans?", "Coffee first, then a trail with a view?", &["label-inbox"]),
            ])
            .unwrap();
    }

    /// CASA 3.1.4: every create, read-for-update, update and delete by id is refused when
    /// the record belongs to another account, and nothing changes or is queued.
    #[test]
    fn records_of_another_account_cannot_be_changed() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let owner = AccountId::from("acct-1");
        let other = AccountId::from("acct-2");
        store.upsert_account(&Account { id: other.clone(), provider: ProviderKind::Sample, display_name: "Other".into(), email: "other@example.com".into(), created_at: 2 }).unwrap();
        let not_owned = |r: Result<()>| assert!(matches!(r, Err(StoreError::NotOwned(_))), "{r:?}");
        let m1 = MessageId::from("m1");

        // Update and delete of messages and labels through local changes.
        for change in [
            LocalChange::SetRead { message_ids: vec![m1.clone()], read: true },
            LocalChange::SetStarred { message_ids: vec![m1.clone()], starred: true },
            LocalChange::Archive { message_ids: vec![m1.clone()] },
            LocalChange::Trash { message_ids: vec![m1.clone()] },
            LocalChange::AddLabel { message_ids: vec![], label_id: LabelId::from("label-user") },
        ] {
            not_owned(store.apply_change(&other, change).map(|_| ()));
        }
        not_owned(store.set_focus_override(&other, &[m1.clone()], Some(true)));
        not_owned(store.set_focus_override_and_rule(&other, &[m1.clone()], Some(true), Some("maya@northstar.example")));
        assert!(store.focus_rules(&other).unwrap().is_empty());
        let m1_now = store.message(&m1).unwrap().unwrap();
        assert!(!m1_now.is_read && !m1_now.is_starred && m1_now.focus_override.is_none());
        assert!(m1_now.label_ids.contains(&LabelId::from("label-inbox")));
        assert!(store.pending_operations(&other).unwrap().is_empty());

        // Drafts: overwrite, delete, and every Outbox action.
        let mut draft = Draft::new(owner.clone(), DraftKind::New, 0);
        draft.to = vec![Address::named("Maya", "maya@northstar.example")];
        draft.subject = "Owner's draft".into();
        store.queue_send(&draft).unwrap();
        let mut hijack = draft.clone();
        hijack.account_id = other.clone();
        hijack.subject = "Replaced".into();
        not_owned(store.save_draft(&hijack));
        not_owned(store.delete_draft(&other, &draft.id));
        not_owned(store.cancel_send(&other, &draft.id).map(|_| ()));
        not_owned(store.resend(&other, &draft.id).map(|_| ()));
        not_owned(store.discard_send(&other, &draft.id));
        let kept = store.draft(&draft.id).unwrap().unwrap();
        assert_eq!((kept.account_id, kept.subject.as_str(), kept.state), (owner.clone(), "Owner's draft", DraftState::Queued));
        // A reply may not point at another account's message.
        let mut reply = Draft::new(other.clone(), DraftKind::Reply, 0);
        reply.in_reply_to = Some(m1.clone());
        not_owned(store.save_draft(&reply));

        // Calendars and events.
        let cal = Calendar { id: CalendarId::from("acct-1:cal"), account_id: owner.clone(), provider_id: None, name: "Cal".into(), color: None, is_primary: true, can_edit: true, visible: true, sort_order: 0, default_reminders: vec![] };
        store.replace_calendars(&owner, &[cal.clone()]).unwrap();
        let event = Event {
            id: EventId::from("acct-1:cal:e1"), account_id: owner.clone(), calendar_id: cal.id.clone(), provider_id: None, ical_uid: None,
            summary: "Standup".into(), description: None, location: None, start: 0, end: 1_800_000, all_day: false,
            status: EventStatus::Confirmed, organizer: None, attendees: vec![], html_link: None, conference_url: None, recurring_event_id: None, updated: 0,
            event_type: None, color: None, reminders: None, original_start: None, wants_conference: false, pending: false,
        };
        store.upsert_events(&[event.clone()]).unwrap();
        not_owned(store.set_calendar_visible(&other, &cal.id, false));
        not_owned(store.delete_event_locally_scoped(&other, &event, RecurrenceScope::This).map(|_| ()));
        let mut edited = event.clone();
        edited.summary = "Renamed".into();
        not_owned(store.apply_series_change(&other, &edited, RecurrenceScope::This).map(|_| ()));
        not_owned(store.apply_event_change(&other, &edited, OperationKind::UpdateEvent { event_id: edited.id.clone(), scope: RecurrenceScope::This }).map(|_| ()));
        let mut foreign = edited.clone();
        foreign.account_id = other.clone();
        not_owned(store.apply_event_change(&other, &foreign, OperationKind::UpdateEvent { event_id: foreign.id.clone(), scope: RecurrenceScope::This }).map(|_| ()));
        let mut planted = edited.clone();
        planted.id = EventId::from("acct-2:cal:planted");
        planted.account_id = other.clone();
        not_owned(store.apply_event_change(&other, &planted, OperationKind::CreateEvent { event_id: planted.id.clone() }).map(|_| ()));

        // Contacts.
        let contact = Contact::new_local(owner.clone(), 0);
        not_owned(store.save_contact_locally(&other, &contact).map(|_| ()));
        assert!(store.contacts(&owner).unwrap().is_empty() && store.pending_operations(&other).unwrap().is_empty());
        assert_eq!(store.event(&event.id).unwrap().unwrap().summary, "Standup");
        assert!(store.calendars(&owner).unwrap()[0].visible);
        assert!(store.pending_operations(&other).unwrap().is_empty());

        // The owner can still do all of it.
        store.apply_change(&owner, LocalChange::SetRead { message_ids: vec![m1.clone()], read: true }).unwrap();
        store.set_calendar_visible(&owner, &cal.id, false).unwrap();
        store.discard_send(&owner, &draft.id).unwrap();
    }

    #[test]
    fn change_and_operation_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlook.sqlite");
        {
            let store = Store::open(&path).unwrap();
            seeded(&store);
            let op = store
                .apply_change(&AccountId::from("acct-1"), LocalChange::SetStarred { message_ids: vec![MessageId::from("m1")], starred: true })
                .unwrap();
            assert_eq!(op.seq, 1);
            store
                .apply_change(&AccountId::from("acct-1"), LocalChange::Archive { message_ids: vec![MessageId::from("m2")] })
                .unwrap();
        }
        // "Crash" and reopen.
        let store = Store::open(&path).unwrap();
        let acct = AccountId::from("acct-1");
        let ops = store.pending_operations(&acct).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].seq, 1);
        assert!(matches!(ops[0].kind, OperationKind::SetStarred { starred: true, .. }));
        assert!(matches!(ops[1].kind, OperationKind::Archive { .. }));
        assert!(store.message(&MessageId::from("m1")).unwrap().unwrap().is_starred);
        let inbox = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap();
        assert_eq!(inbox.len(), 1, "archived message left the inbox");
        assert!(inbox[0].pending, "pending indicator is derived from the queue");
        let archive = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Archive), ListFilter::All, None).unwrap();
        assert_eq!(archive.len(), 1);
        assert_eq!(store.account_status(&acct).unwrap().pending_operations, 2);
    }

    #[test]
    fn unstarring_a_conversation_clears_every_starred_message_in_it() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        // One conversation: two older starred messages, a newer one that is not (#39), and a
        // newest one in Trash, which the Inbox row doesn't show.
        let at = |id: &str, minutes: i64, labels: &[&str], starred: bool| {
            let mut m = message(id, "Plan", id, labels);
            m.conversation_id = ConversationId::from("conv-thread");
            m.date += minutes * 60_000;
            m.is_starred = starred;
            m
        };
        store.upsert_messages(&[at("t1", 0, &["label-inbox"], true), at("t2", 1, &["label-inbox"], true), at("t3", 2, &["label-inbox"], false), at("t4", 3, &["label-trash"], false)]).unwrap();
        let mut index = store.mail_index(&acct).unwrap();
        let thread = [ConversationId::from("conv-thread")];
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let starred = |index: &MailIndex| index.conversations("jason@example.com", &MailboxView::Kind(LabelKind::Starred), ListFilter::All, None).iter().any(|c| c.id == thread[0]);
        assert!(starred(&index), "a starred older message stars the conversation");

        let mut off = index.star_targets(&thread, &inbox, false);
        off.sort();
        assert_eq!(off, vec![MessageId::from("t1"), MessageId::from("t2")], "unstar clears every starred message, not the newest");
        index.apply(&LocalChange::SetStarred { message_ids: off, starred: false });
        assert!(!starred(&index), "the conversation leaves Starred");

        assert_eq!(index.star_targets(&thread, &inbox, true), vec![MessageId::from("t3")], "star marks the newest message the row shows");
        assert_eq!(index.star_targets(&thread, &MailboxView::Kind(LabelKind::Trash), true), vec![MessageId::from("t4")], "in Trash, the trashed one");
        assert!(index.star_targets(&[ConversationId::from("missing")], &inbox, false).is_empty());
    }

    #[test]
    fn unread_list_can_keep_the_open_conversation_after_it_is_read() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let account = account();
        let owner = &account.email;
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let open = ConversationId::from("conv-m1");
        let message = MessageId::from("m1");
        let mut index = store.mail_index(&account.id).unwrap();
        let before = index.conversations(owner, &inbox, ListFilter::Unread, None);
        assert_eq!(before.len(), 2);
        index.apply(&LocalChange::SetRead { message_ids: vec![message.clone()], read: true });

        let with_open = index.conversations_including(owner, &inbox, ListFilter::Unread, None, Some(&open));
        assert!(with_open.iter().map(|c| &c.id).eq(before.iter().map(|c| &c.id)));
        assert!(!with_open.iter().find(|c| c.id == open).unwrap().is_unread());
        assert_eq!(index.view_count(owner, &inbox, None), 1);
        let without_open = index.conversations(owner, &inbox, ListFilter::Unread, None);
        assert_eq!(without_open.len(), 1);
        assert_ne!(without_open[0].id, open);

        let hits = BTreeSet::from([message.clone()]);
        assert!(index.conversations_matching(&hits, owner, ListFilter::Unread).is_empty());
        let search = index.conversations_matching_including(&hits, owner, ListFilter::Unread, Some(&open));
        assert_eq!(search.len(), 1);
        assert!(!search[0].is_unread());
        assert!(index.conversations_matching_including(&BTreeSet::new(), owner, ListFilter::Unread, Some(&open)).is_empty());

        index.apply(&LocalChange::Archive { message_ids: vec![message] });
        assert_eq!(index.conversations_including(owner, &inbox, ListFilter::Unread, None, Some(&open)), without_open);
    }

    #[test]
    fn in_memory_index_matches_the_store_after_each_change() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let owner = "jason@example.com";
        let m1 = || vec![MessageId::from("m1")];
        let m2 = || vec![MessageId::from("m2")];
        let changes = [
            LocalChange::SetRead { message_ids: m1(), read: true },
            LocalChange::SetStarred { message_ids: m2(), starred: true },
            LocalChange::Archive { message_ids: m1() },
            LocalChange::AddLabel { message_ids: m2(), label_id: LabelId::from("label-user") },
            LocalChange::Trash { message_ids: m2() },
            LocalChange::Untrash { message_ids: m2() },
            LocalChange::RemoveLabel { message_ids: m1(), label_id: LabelId::from("label-user") },
        ];
        let views = [
            MailboxView::Kind(LabelKind::Inbox),
            MailboxView::Kind(LabelKind::Archive),
            MailboxView::Kind(LabelKind::Starred),
            MailboxView::Kind(LabelKind::Trash),
            MailboxView::Label(LabelId::from("label-user")),
        ];
        let mut index = store.mail_index(&acct).unwrap();
        for change in changes {
            index.apply(&change);
            store.apply_change(&acct, change.clone()).unwrap();
            let fresh = store.mail_index(&acct).unwrap();
            for view in &views {
                assert_eq!(
                    index.conversations(owner, view, ListFilter::All, None),
                    fresh.conversations(owner, view, ListFilter::All, None),
                    "{view:?} after {change:?}"
                );
                assert_eq!(index.view_count(owner, view, None), fresh.view_count(owner, view, None));
                // The badge counts what the list would show, without building the list.
                for focus in [None, Some(FocusTab::Focused), Some(FocusTab::Other)] {
                    let convs = index.conversations(owner, view, ListFilter::All, focus);
                    let expected = match view {
                        MailboxView::Kind(LabelKind::Inbox) | MailboxView::Label(_) => convs.iter().filter(|c| c.is_unread()).count(),
                        _ => convs.len(),
                    };
                    assert_eq!(index.view_count(owner, view, focus), expected, "{view:?} {focus:?} after {change:?}");
                }
            }
        }
    }

    #[test]
    fn imap_archive_excludes_unrelated_user_folders_while_gmail_keeps_archived_labels() {
        let store = Store::open_in_memory().unwrap();
        let owner = "jason@example.com";

        // 1. IMAP / M365 account with a real server-backed Archive folder and custom folders.
        let imap = AccountId::from("imap-m365");
        store
            .upsert_account(&Account {
                id: imap.clone(),
                provider: ProviderKind::Imap,
                display_name: "Work".into(),
                email: owner.into(),
                created_at: 1,
            })
            .unwrap();
        for (id, kind, name, pid) in [
            ("imap-inbox", LabelKind::Inbox, "Inbox", Some("INBOX")),
            ("imap-archive", LabelKind::Archive, "Archive", Some("Archive")),
            ("imap-sent", LabelKind::Sent, "Sent", Some("Sent Items")),
            ("imap-trash", LabelKind::Trash, "Trash", Some("Deleted Items")),
            ("imap-clients", LabelKind::User, "Clients", Some("Clients")),
        ] {
            store
                .upsert_label(&Label {
                    id: LabelId::from(id),
                    account_id: imap.clone(),
                    kind,
                    name: name.into(),
                    provider_id: pid.map(ProviderId::from),
                    color: None,
                    sort_order: 0,
                })
                .unwrap();
        }
        let mk = |acct: &AccountId, id: &str, labels: &[&str]| {
            let mut m = message(id, id, id, labels);
            m.account_id = acct.clone();
            m
        };
        store
            .upsert_messages(&[
                mk(&imap, "m-archive", &["imap-archive"]),
                mk(&imap, "m-clients", &["imap-clients"]),
                mk(&imap, "m-pending", &["imap-inbox"]),
            ])
            .unwrap();
        // Archiving locally removes Inbox (label_ids becomes empty until IMAP sync moves it).
        store.apply_change(&imap, LocalChange::Archive { message_ids: vec![MessageId::from("m-pending")] }).unwrap();

        let imap_index = store.mail_index(&imap).unwrap();
        let imap_archive: Vec<String> = imap_index
            .conversations(owner, &MailboxView::Kind(LabelKind::Archive), ListFilter::All, None)
            .into_iter()
            .map(|c| c.subject)
            .collect();
        assert!(imap_archive.contains(&"m-archive".to_owned()), "server Archive mail is shown: {imap_archive:?}");
        assert!(imap_archive.contains(&"m-pending".to_owned()), "locally archived mail is shown: {imap_archive:?}");
        assert!(!imap_archive.contains(&"m-clients".to_owned()), "unrelated custom folder mail must not leak into Archive: {imap_archive:?}");

        // 2. Gmail account without a LabelKind::Archive folder keeps archived labeled mail in Archive.
        let gmail = AccountId::from("gmail-acct");
        store
            .upsert_account(&Account {
                id: gmail.clone(),
                provider: ProviderKind::Gmail,
                display_name: "Personal".into(),
                email: owner.into(),
                created_at: 2,
            })
            .unwrap();
        for (id, kind, name, pid) in [
            ("g-inbox", LabelKind::Inbox, "Inbox", Some("INBOX")),
            ("g-sent", LabelKind::Sent, "Sent", Some("SENT")),
            ("g-trash", LabelKind::Trash, "Trash", Some("TRASH")),
            ("g-work", LabelKind::User, "Work", Some("Label_1")),
        ] {
            store
                .upsert_label(&Label {
                    id: LabelId::from(id),
                    account_id: gmail.clone(),
                    kind,
                    name: name.into(),
                    provider_id: pid.map(ProviderId::from),
                    color: None,
                    sort_order: 0,
                })
                .unwrap();
        }
        store.upsert_messages(&[mk(&gmail, "g-labeled", &["g-work"])]).unwrap();
        let gmail_index = store.mail_index(&gmail).unwrap();
        let gmail_archive: Vec<String> = gmail_index
            .conversations(owner, &MailboxView::Kind(LabelKind::Archive), ListFilter::All, None)
            .into_iter()
            .map(|c| c.subject)
            .collect();
        assert_eq!(gmail_archive, vec!["g-labeled"]);
    }

    #[test]
    fn delete_forever_removes_the_rows_and_keeps_the_provider_ids_for_the_server() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut gone = message("m3", "Old receipt", "Thanks for your order.", &["label-trash"]);
        gone.provider_id = Some(ProviderId("Trash;7;42".into()));
        store.upsert_messages(&[gone]).unwrap();
        let mut index = store.mail_index(&acct).unwrap();
        assert_eq!(index.messages_labelled(LabelKind::Trash), vec![MessageId::from("m3")]);
        let change = LocalChange::DeleteForever { message_ids: vec![MessageId::from("m3")], folder: None };
        index.apply(&change);
        let op = store.apply_change(&acct, change).unwrap();

        assert!(store.message(&MessageId::from("m3")).unwrap().is_none());
        assert_eq!(op.kind, OperationKind::DeleteForever { message_ids: vec![MessageId::from("m3")], provider_ids: vec![ProviderId("Trash;7;42".into())], folder: None });
        assert!(store.pending_message_ids(&acct).unwrap().contains(&MessageId::from("m3")), "a download must not bring it back before the server deletes it");
        let fresh = store.mail_index(&acct).unwrap();
        let trash = MailboxView::Kind(LabelKind::Trash);
        assert!(index.conversations("jason@example.com", &trash, ListFilter::All, None).is_empty());
        assert!(index.messages_labelled(LabelKind::Trash).is_empty());
        assert_eq!(index.conversations("jason@example.com", &trash, ListFilter::All, None), fresh.conversations("jason@example.com", &trash, ListFilter::All, None));
    }

    #[test]
    fn delete_forever_refuses_another_accounts_messages() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let other = AccountId::from("acct-2");
        store.upsert_account(&Account { id: other.clone(), provider: ProviderKind::Sample, display_name: "Other".into(), email: "other@example.com".into(), created_at: 2 }).unwrap();
        assert!(store.apply_change(&other, LocalChange::DeleteForever { message_ids: vec![MessageId::from("m1")], folder: None }).is_err());
        assert!(store.message(&MessageId::from("m1")).unwrap().is_some());
    }

    #[test]
    fn renamed_imap_folders_rewrite_message_and_queued_deletion_ids() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let with_pid = |id: &str, pid: &str| {
            let mut m = message(id, id, "", &["label-user"]);
            m.provider_id = Some(ProviderId(pid.into()));
            m
        };
        store.upsert_messages(&[with_pid("m3", "Work\u{1f}7\u{1f}1"), with_pid("m4", "Workshop\u{1f}7\u{1f}3"), with_pid("m5", "Work\u{1f}7\u{1f}2")]).unwrap();
        store.apply_change(&acct, LocalChange::DeleteForever { message_ids: vec![MessageId::from("m5")], folder: None }).unwrap();

        let renamed = Label { id: LabelId::from("label-jobs"), name: "Jobs".into(), provider_id: Some(ProviderId("Jobs".into())), ..label(LabelKind::User, "Jobs") };
        store.rename_folders(&acct, &[(LabelId::from("label-user"), renamed)], &[("Work\u{1f}".into(), "Jobs\u{1f}".into())]).unwrap();
        let pid_of = |id: &str| store.message(&MessageId::from(id)).unwrap().unwrap().provider_id.unwrap().0;
        assert_eq!(pid_of("m3"), "Jobs\u{1f}7\u{1f}1");
        assert_eq!(pid_of("m4"), "Workshop\u{1f}7\u{1f}3", "another folder that only starts the same way");
        let ops = store.pending_operations(&acct).unwrap();
        assert_eq!(ops[0].kind, OperationKind::DeleteForever { message_ids: vec![MessageId::from("m5")], provider_ids: vec![ProviderId("Jobs\u{1f}7\u{1f}2".into())], folder: None });
    }

    #[test]
    fn a_renamed_folder_rewrites_queued_label_operations_to_its_new_id() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let old = LabelId::from("label-user");
        store.apply_change(&acct, LocalChange::AddLabel { message_ids: vec![MessageId::from("m2")], label_id: old.clone() }).unwrap();
        store.apply_change(&acct, LocalChange::RemoveLabel { message_ids: vec![MessageId::from("m1")], label_id: old.clone() }).unwrap();
        store.apply_change(&acct, LocalChange::AddLabel { message_ids: vec![MessageId::from("m2")], label_id: LabelId::from("label-inbox") }).unwrap();

        let renamed = Label { id: LabelId::from("label-jobs"), name: "Jobs".into(), provider_id: Some(ProviderId("Jobs".into())), ..label(LabelKind::User, "Jobs") };
        store.rename_label(&acct, &old, &renamed).unwrap();
        let kinds: Vec<OperationKind> = store.pending_operations(&acct).unwrap().into_iter().map(|o| o.kind).collect();
        assert_eq!(
            kinds,
            vec![
                OperationKind::AddLabel { message_ids: vec![MessageId::from("m2")], label_id: renamed.id.clone() },
                OperationKind::RemoveLabel { message_ids: vec![MessageId::from("m1")], label_id: renamed.id.clone() },
                OperationKind::AddLabel { message_ids: vec![MessageId::from("m2")], label_id: LabelId::from("label-inbox") },
            ]
        );
    }

    #[test]
    fn a_renamed_folder_keeps_its_messages_under_the_new_id() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let old = LabelId::from("label-user");
        let renamed = Label { id: LabelId::from("label-renamed"), name: "Clients".into(), provider_id: Some(ProviderId("Clients".into())), ..label(LabelKind::User, "Clients") };
        store.rename_label(&acct, &old, &renamed).unwrap();
        let labels = store.labels(&acct).unwrap();
        assert!(labels.iter().any(|l| l.id == renamed.id && l.name == "Clients") && !labels.iter().any(|l| l.id == old));
        let index = store.mail_index(&acct).unwrap();
        let in_new = index.conversations("jason@example.com", &MailboxView::Label(renamed.id.clone()), ListFilter::All, None);
        assert_eq!(in_new.len(), 1, "m1 follows the folder");
    }

    #[test]
    fn deleting_a_folder_removes_its_mail_only_when_asked() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let other = AccountId::from("acct-2");
        store.upsert_account(&Account { id: other.clone(), provider: ProviderKind::Sample, display_name: "Other".into(), email: "other@example.com".into(), created_at: 2 }).unwrap();
        assert!(store.delete_label(&other, &LabelId::from("label-user"), true).is_err(), "another account's label");
        assert!(store.rename_label(&other, &LabelId::from("label-user"), &label(LabelKind::User, "X")).is_err());

        store.delete_label(&acct, &LabelId::from("label-user"), false).unwrap();
        assert!(store.message(&MessageId::from("m1")).unwrap().is_some(), "Gmail: the message only loses the label");

        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        store.delete_label(&acct, &LabelId::from("label-user"), true).unwrap();
        assert!(store.message(&MessageId::from("m1")).unwrap().is_none(), "IMAP: the server deleted it with the folder");
        assert!(store.message(&MessageId::from("m2")).unwrap().is_some());
    }

    #[test]
    fn unread_in_lists_only_the_views_unread_messages() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let owner = "jason@example.com";
        let mut index = store.mail_index(&acct).unwrap();
        let ids = |v: &[&str]| v.iter().map(|i| MessageId::from(*i)).collect::<BTreeSet<_>>();
        let unread = |index: &MailIndex, view: MailboxView| index.unread_in(owner, &view).into_iter().collect::<BTreeSet<_>>();
        assert_eq!(unread(&index, MailboxView::Kind(LabelKind::Inbox)), ids(&["m1", "m2"]));
        assert_eq!(unread(&index, MailboxView::Label(LabelId::from("label-user"))), ids(&["m1"]));
        index.apply(&LocalChange::SetRead { message_ids: vec![MessageId::from("m1")], read: true });
        assert_eq!(unread(&index, MailboxView::Kind(LabelKind::Inbox)), ids(&["m2"]));
        index.apply(&LocalChange::Trash { message_ids: vec![MessageId::from("m2")] });
        assert!(unread(&index, MailboxView::Kind(LabelKind::Inbox)).is_empty());
        assert_eq!(unread(&index, MailboxView::Kind(LabelKind::Trash)), ids(&["m2"]));
    }

    #[test]
    fn index_answers_recipients_and_thread_members_like_the_store() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let index = store.mail_index(&acct).unwrap();
        for prefix in ["", "ma", "jason", "nobody"] {
            assert_eq!(index.known_recipients(prefix, 5), store.known_recipients(&acct, prefix, 5).unwrap(), "{prefix}");
        }
        assert_eq!(index.message_ids_in(&ConversationId::from("conv-m1")), vec![MessageId::from("m1")]);
        assert!(index.message_ids_in(&ConversationId::from("missing")).is_empty());
    }

    #[test]
    fn visible_message_ids_follow_the_views_trash_split() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let mut reply = message("m3", "Re: Launch creative — final review", "Looks good.", &["label-inbox"]);
        reply.conversation_id = ConversationId::from("conv-m1");
        reply.date = 1_000_001;
        store.upsert_messages(&[reply]).unwrap();
        let mut index = store.mail_index(&AccountId::from("acct-1")).unwrap();
        let conv = ConversationId::from("conv-m1");
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let trash = MailboxView::Kind(LabelKind::Trash);
        assert_eq!(index.visible_message_ids_in(&conv, &inbox), vec![MessageId::from("m1"), MessageId::from("m3")]);
        assert!(index.visible_message_ids_in(&conv, &trash).is_empty());
        index.apply(&LocalChange::Trash { message_ids: vec![MessageId::from("m3")] });
        // The reply sits in Trash now: each view sees only its own half of the conversation.
        assert_eq!(index.visible_message_ids_in(&conv, &inbox), vec![MessageId::from("m1")]);
        assert_eq!(index.visible_message_ids_in(&conv, &trash), vec![MessageId::from("m3")]);
        assert!(index.visible_message_ids_in(&ConversationId::from("missing"), &inbox).is_empty());
    }

    #[test]
    fn ungrouped_mode_splits_threads_and_keeps_sent_replies_out_of_inbox() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let owner = "jason@example.com";
        let conv = ConversationId::from("conv-m1");
        let mut received_read = message("m3", "Re: Launch creative — final review", "Follow-up question.", &["label-inbox"]);
        received_read.conversation_id = conv.clone();
        received_read.date = 1_000_001;
        received_read.is_read = true;
        let mut sent_reply = message("m4", "Re: Launch creative — final review", "My reply.", &["label-sent"]);
        sent_reply.conversation_id = conv.clone();
        sent_reply.date = 1_000_002;
        sent_reply.is_read = true;
        sent_reply.is_outgoing = true;
        sent_reply.from = Address::named("Jason", owner);
        store.upsert_messages(&[received_read, sent_reply]).unwrap();
        let index = store.mail_index(&acct).unwrap();

        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let sent = MailboxView::Kind(LabelKind::Sent);

        // Grouped mode still folds the Sent reply into the Inbox conversation.
        let grouped_inbox = index.conversations_including_mode(owner, &inbox, ListFilter::All, None, None, None, true);
        let grouped_thread = grouped_inbox.iter().find(|c| c.id == conv).unwrap();
        assert_eq!(grouped_thread.message_count, 3);
        assert_eq!(grouped_thread.latest_message_id, MessageId::from("m4"));
        assert_eq!(index.view_count_mode(owner, &inbox, None, true), 2);

        // Ungrouped mode shows each Inbox message independently and excludes the Sent reply.
        let flat_inbox = index.conversations_including_mode(owner, &inbox, ListFilter::All, None, None, None, false);
        let flat_ids: Vec<&str> = flat_inbox.iter().map(|c| c.latest_message_id.as_str()).collect();
        assert_eq!(flat_ids, vec!["m3", "m1", "m2"]);
        assert!(flat_inbox.iter().all(|c| c.message_count == 1));

        let flat_sent = index.conversations_including_mode(owner, &sent, ListFilter::All, None, None, None, false);
        let sent_ids: Vec<&str> = flat_sent.iter().map(|c| c.latest_message_id.as_str()).collect();
        assert_eq!(sent_ids, vec!["m4"]);

        // Unread counts and Mark All as Read match the individual messages in Inbox.
        assert_eq!(index.view_count_mode(owner, &inbox, None, false), 2);
        let flat_unread: BTreeSet<MessageId> = index.unread_in_mode(owner, &inbox, false).into_iter().collect();
        assert_eq!(flat_unread, [MessageId::from("m1"), MessageId::from("m2")].into_iter().collect());

        // Search returns each matching message as its own row when ungrouped.
        let hits: BTreeSet<MessageId> = [MessageId::from("m1"), MessageId::from("m3"), MessageId::from("m4")].into_iter().collect();
        let flat_hits = index.conversations_matching_including_mode(&hits, owner, ListFilter::All, None, None, false);
        let hit_ids: Vec<&str> = flat_hits.iter().map(|c| c.latest_message_id.as_str()).collect();
        assert_eq!(hit_ids, vec!["m4", "m3", "m1"]);
    }

    #[test]
    fn a_late_autosave_does_not_unqueue_a_sent_draft() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut draft = Draft::new(acct.clone(), DraftKind::New, 10);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Agenda".into();
        draft.body_text = "Points.".into();
        assert!(store.save_editing_draft(&draft).unwrap(), "a new draft is saved");
        store.queue_send(&draft).unwrap();
        assert!(!store.save_editing_draft(&draft).unwrap(), "the queued message is left alone");
        assert_eq!(store.drafts(&acct, true).unwrap().len(), 1);
        assert_eq!(store.pending_count(&acct).unwrap(), 1);
    }

    #[test]
    fn a_late_background_save_never_replaces_newer_text() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut older = Draft::new(acct.clone(), DraftKind::New, 10);
        older.body_text = "Hel".into();
        older.updated_at = 100;
        let mut newer = older.clone();
        newer.body_text = "Hello there".into();
        newer.updated_at = 200;
        store.save_draft(&newer).unwrap();
        assert!(!store.save_editing_draft(&older).unwrap());
        assert_eq!(store.draft(&older.id).unwrap().unwrap().body_text, "Hello there");
    }

    #[test]
    fn index_leaves_bodies_out() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let index = store.mail_index(&AccountId::from("acct-1")).unwrap();
        let m = index.message(&MessageId::from("m1")).unwrap();
        assert!(m.body.text.is_none() && m.body.html.is_none());
        assert!(m.has_label(&LabelId::from("label-inbox")));
    }

    #[test]
    fn failed_change_leaves_no_operation() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let err = store.apply_change(&acct, LocalChange::AddLabel { message_ids: vec![MessageId::from("m1")], label_id: LabelId::from("missing") });
        assert!(err.is_err(), "foreign key violation must fail the transaction");
        assert_eq!(store.pending_count(&acct).unwrap(), 0);
        assert!(!store.message(&MessageId::from("m1")).unwrap().unwrap().has_label(&LabelId::from("missing")));
    }

    #[test]
    fn draft_queue_and_cancel_are_atomic_and_durable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlook.sqlite");
        let acct = AccountId::from("acct-1");
        let draft_id;
        {
            let store = Store::open(&path).unwrap();
            seeded(&store);
            let mut draft = Draft::new(acct.clone(), DraftKind::New, 10);
            draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
            draft.subject = "Agenda".into();
            draft.body_text = "A few things to cover.".into();
            store.save_draft(&draft).unwrap();
            draft_id = draft.id.clone();
            let op = store.queue_send(&draft).unwrap();
            assert!(matches!(op.kind, OperationKind::SendDraft { .. }));
        }
        let store = Store::open(&path).unwrap();
        let outbox = store.drafts(&acct, true).unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].state, DraftState::Queued);
        assert_eq!(store.drafts(&acct, false).unwrap().len(), 0);
        assert_eq!(store.account_status(&acct).unwrap().outbox_items, 1);

        let restored = store.cancel_send(&acct, &draft_id).unwrap();
        assert_eq!(restored.state, DraftState::Editing);
        assert_eq!(store.pending_count(&acct).unwrap(), 0);
        assert_eq!(store.drafts(&acct, false).unwrap().len(), 1);

        // Empty recipients are rejected before anything is written.
        let mut bad = restored.clone();
        bad.to.clear();
        assert!(store.queue_send(&bad).is_err());
        assert_eq!(store.pending_count(&acct).unwrap(), 0);
    }

    #[test]
    fn send_claim_and_cancellation_use_the_current_queue_entry() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let account = AccountId::from("acct-1");
        let mut draft = Draft::new(account.clone(), DraftKind::New, 10);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];

        let cancelled = store.queue_send(&draft).unwrap();
        assert!(store.queue_send(&draft).is_err());
        assert_eq!(store.pending_operations(&account).unwrap(), vec![cancelled.clone()]);
        assert!(store.claim_send(&cancelled, 60_000).unwrap().is_none());

        let restored = store.cancel_send(&account, &draft.id).unwrap();
        let queued = store.queue_send(&restored).unwrap();
        assert!(store.claim_send(&cancelled, 0).unwrap().is_none());
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Queued);

        let (claimed, reconcile) = store.claim_send(&queued, 0).unwrap().unwrap();
        assert!(!reconcile);
        assert_eq!(claimed.state, DraftState::Sending);
        assert_eq!(store.pending_operations(&account).unwrap()[0].state, OperationState::InFlight);
        assert!(store.claim_send(&queued, 0).unwrap().is_none());
        assert!(store.cancel_send(&account, &draft.id).is_err());
        store.finish_send_attempt(&queued, &DraftState::Uncertain, "unknown").unwrap();
        assert_eq!(store.draft(&draft.id).unwrap().unwrap().state, DraftState::Uncertain);
        assert_eq!(store.pending_operations(&account).unwrap()[0].state, OperationState::Uncertain);
    }

    #[test]
    fn draft_attachments_keep_their_content_id() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut draft = Draft::new(acct.clone(), DraftKind::Forward, 10);
        let attach = |name: &str, content_id: Option<&str>| DraftAttachment {
            id: AttachmentId::generate(),
            filename: name.into(),
            mime_type: "image/png".into(),
            size_bytes: 4,
            local_path: format!("/outgoing/{name}"),
            content_id: content_id.map(str::to_owned),
        };
        draft.attachments = vec![attach("chart.png", None), attach("logo.png", Some("logo@example"))];
        store.save_draft(&draft).unwrap();
        let loaded = store.draft(&draft.id).unwrap().unwrap();
        assert_eq!(loaded.attachments, draft.attachments);
        assert_eq!(loaded.attachments.iter().filter(|a| a.is_listed()).count(), 1);
    }

    #[test]
    fn a_draft_keeps_the_signature_it_was_given() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut draft = Draft::new(acct.clone(), DraftKind::New, 10);
        draft.signature_id = Some("sig-work".into());
        draft.signature_html = Some("<p>Jason<br><img src=\"cid:sig-1@overlook\"></p>".into());
        store.save_draft(&draft).unwrap();
        let loaded = store.draft(&draft.id).unwrap().unwrap();
        assert_eq!((loaded.signature_id.as_deref(), loaded.signature_html.as_deref()), (Some("sig-work"), draft.signature_html.as_deref()));

        // Choosing no signature removes it; saving again does not duplicate it.
        draft.signature_id = None;
        draft.signature_html = None;
        store.save_draft(&draft).unwrap();
        let loaded = store.draft(&draft.id).unwrap().unwrap();
        assert_eq!((loaded.signature_id, loaded.signature_html), (None, None));

        // It goes with the draft.
        draft.signature_html = Some("<p>x</p>".into());
        store.save_draft(&draft).unwrap();
        store.delete_draft(&acct, &draft.id).unwrap();
        assert_eq!(store.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM draft_signatures", [], |r| r.get::<_, i64>(0))?)).unwrap(), 0);
    }

    #[test]
    fn complete_send_stores_message_and_clears_draft() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut draft = Draft::new(acct.clone(), DraftKind::New, 10);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Agenda".into();
        store.save_draft(&draft).unwrap();
        let op = store.queue_send(&draft).unwrap();
        let mut sent = message("sent-1", "Agenda", "body", &["label-sent"]);
        sent.from = Address::named("Jason", "jason@example.com");
        sent.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        sent.is_outgoing = true;
        sent.is_read = true;
        store.complete_send(&draft.id, &op.id, &sent).unwrap();
        assert!(store.draft(&draft.id).unwrap().is_none());
        assert_eq!(store.pending_count(&acct).unwrap(), 0);
        let sent_view = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Sent), ListFilter::All, None).unwrap();
        assert_eq!(sent_view.len(), 1);
        assert_eq!(sent_view[0].participant_line(), "Maya Chen", "sent conversations name the recipients");
    }

    #[test]
    fn search_and_coverage() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let hits = store.search(&acct, "launch mater").unwrap();
        assert_eq!(hits, vec![MessageId::from("m1")]);
        let hits = store.search(&acct, "maya").unwrap();
        assert_eq!(hits.len(), 2, "sender names are indexed");
        assert!(store.search(&acct, "   ").unwrap().is_empty());
        let mut headers_only = message("m3", "Receipt", "", &["label-inbox"]);
        headers_only.body = Body::default();
        store.upsert_messages(&[headers_only]).unwrap();
        let coverage = store.search_coverage(&acct).unwrap();
        assert_eq!(coverage.messages_total, 3);
        assert_eq!(coverage.bodies_cached, 2);
        assert!(coverage.sentence().contains("1 have headers only"));
    }

    #[test]
    fn structured_search_filters_compound_negation_and_or() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");

        let mut closing = message("m-closing", "Closing Disclosure Q4", "Please wire on Monday.", &["label-inbox"]);
        closing.from = Address::named("Jason", "jason@example.com");
        closing.to = vec![Address::named("Howard Rouse", "howard.rouse@mortgageautomator.com")];
        closing.cc = vec![Address::named("Escrow Team", "escrow@mortgageautomator.com")];
        closing.bcc = vec![Address::new(None, "compliance@example.com")];
        closing.is_read = false;
        closing.is_starred = true;
        closing.is_outgoing = true;
        closing.date = overlook_core::tz::parse_rfc3339("2026-12-03T18:00:00Z").unwrap();
        closing.attachments = vec![Attachment {
            id: AttachmentId::from("att-pdf"),
            message_id: MessageId::from("m-closing"),
            filename: "closing_statement_100%.pdf".into(),
            mime_type: "application/pdf".into(),
            size_bytes: 2 * 1024 * 1024,
            local_path: None,
            provider_id: None,
            content_id: None,
        }];

        let mut archived_inline = message("m-inline", "Weekly Update", "Only an inline signature graphic.", &[]);
        archived_inline.from = Address::named("Howard Rouse", "howard.rouse@mortgageautomator.com");
        archived_inline.to = vec![Address::named("Jason", "jason@example.com")];
        archived_inline.is_read = true;
        archived_inline.date = overlook_core::tz::parse_rfc3339("2026-11-10T10:00:00Z").unwrap();
        archived_inline.attachments = vec![Attachment {
            id: AttachmentId::from("att-cid"),
            message_id: MessageId::from("m-inline"),
            filename: "logo.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 1200,
            local_path: None,
            provider_id: None,
            content_id: Some("cid-logo".into()),
        }];

        store.upsert_messages(&[closing, archived_inline]).unwrap();

        let now_ms = overlook_core::tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();
        assert_eq!(
            store.search_at(&acct, "to:howard.rouse@mortgageautomator.com", now_ms).unwrap(),
            vec![MessageId::from("m-closing")]
        );
        assert_eq!(
            store.search_at(&acct, "participant:howard.rouse@mortgageautomator.com", now_ms).unwrap(),
            vec![MessageId::from("m-closing"), MessageId::from("m-inline")]
        );
        assert_eq!(
            store.search_at(&acct, "cc:escrow bcc:compliance is:unread is:starred", now_ms).unwrap(),
            vec![MessageId::from("m-closing")]
        );
        assert_eq!(
            store.search_at(&acct, "from:me", now_ms).unwrap(),
            vec![MessageId::from("m-closing")]
        );
        assert_eq!(
            store.search_at(&acct, "in:archive to:me", now_ms).unwrap(),
            vec![MessageId::from("m-inline")]
        );
        // `has:attachment` ignores inline CID images.
        assert_eq!(
            store.search_at(&acct, "has:attachment", now_ms).unwrap(),
            vec![MessageId::from("m-closing")]
        );
        // LIKE wildcard characters `%` and `_` in filename match literally rather than acting as wildcards.
        assert_eq!(
            store.search_at(&acct, "filename:100%", now_ms).unwrap(),
            vec![MessageId::from("m-closing")]
        );
        assert!(store.search_at(&acct, "filename:1000", now_ms).unwrap().is_empty());

        // Compound + size + relative date + quoted phrase + negation.
        assert_eq!(
            store
                .search_at(
                    &acct,
                    "to:howard.rouse@mortgageautomator.com has:attachment subject:\"Closing Disclosure\" larger:1m newer_than:7d -wire",
                    now_ms
                )
                .unwrap(),
            Vec::<MessageId>::new()
        );
        assert_eq!(
            store
                .search_at(
                    &acct,
                    "to:howard.rouse@mortgageautomator.com has:attachment subject:\"Closing Disclosure\" larger:1m newer_than:7d \"wire on\"",
                    now_ms
                )
                .unwrap(),
            vec![MessageId::from("m-closing")]
        );
        // `in:archive` and `OR`.
        assert_eq!(
            store
                .search_at(&acct, "in:archive OR bcc:compliance", now_ms)
                .unwrap(),
            vec![MessageId::from("m-closing"), MessageId::from("m-inline")]
        );
    }

    #[test]
    fn settings_round_trip_and_recipients() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        for pref in AppearancePreference::ALL {
            store.set_setting("appearance", &pref).unwrap();
            assert_eq!(store.setting::<AppearancePreference>("appearance").unwrap(), Some(pref));
        }
        assert_eq!(store.setting::<AppearancePreference>("nope").unwrap(), None);
        let recipients = store.known_recipients(&AccountId::from("acct-1"), "ma", 5).unwrap();
        assert_eq!(recipients[0].email, "maya@northstar.example");
    }

    #[test]
    fn remote_merge_respects_pending_intent_and_keeps_bodies() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        // Local change pending: unread message starred by the user.
        store.apply_change(&acct, LocalChange::SetStarred { message_ids: vec![MessageId::from("m1")], starred: true }).unwrap();
        let protected = store.pending_message_ids(&acct).unwrap();
        // Remote says m1 is read, not starred, and only sends headers; m2 was deleted remotely.
        let mut remote = message("m1", "Launch creative — final review", "", &["label-inbox"]);
        remote.body = Body::default();
        remote.is_read = true;
        remote.is_starred = false;
        store.merge_remote_messages(&[remote], &protected).unwrap();
        let m1 = store.message(&MessageId::from("m1")).unwrap().unwrap();
        assert!(m1.is_starred, "pending local intent wins");
        assert!(!m1.is_read);
        assert!(m1.body.is_cached(), "existing body kept when remote sends headers only");
        assert_eq!(store.delete_messages(&[MessageId::from("m2")]).unwrap(), 1);
        assert!(store.message(&MessageId::from("m2")).unwrap().is_none());

        // Unprotected merge takes remote flags.
        let mut remote = message("m1", "Launch creative — final review", "new body", &["label-inbox"]);
        remote.is_read = true;
        remote.is_starred = false;
        store.merge_remote_messages(&[remote], &BTreeSet::new()).unwrap();
        let m1 = store.message(&MessageId::from("m1")).unwrap().unwrap();
        assert!(m1.is_read && !m1.is_starred);
        assert_eq!(m1.body.text.as_deref(), Some("new body"));

        store.replace_labels(&acct, &[label(LabelKind::Inbox, "Inbox")]).unwrap();
        assert_eq!(store.labels(&acct).unwrap().len(), 1);
        assert!(store.account_by_email(ProviderKind::Sample, "JASON@example.com").unwrap().is_some());
        store.delete_account(&acct).unwrap();
        assert!(store.accounts().unwrap().is_empty());
        assert_eq!(store.message_count(&acct).unwrap(), 0);
    }

    #[test]
    fn offline_folders_are_hidden_from_accounts_and_never_wait_to_sync() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let offline = store.offline_account().unwrap();
        assert_eq!(store.offline_account().unwrap(), offline, "asking again finds the same account");
        assert_eq!(store.accounts().unwrap().iter().map(|a| a.id.clone()).collect::<Vec<_>>(), vec![AccountId::from("acct-1")]);

        let folder = Label { id: LabelId::from("offline-folder:taxes"), account_id: offline.id.clone(), kind: LabelKind::User, name: "Taxes".into(), provider_id: None, color: None, sort_order: 0 };
        store.upsert_label(&folder).unwrap();
        let mut kept = message("offline:1", "2025 return", "Attached", &["offline-folder:taxes"]);
        kept.account_id = offline.id.clone();
        store.upsert_messages(&[kept]).unwrap();
        store.set_provider_ids(&[(MessageId::from("offline:1"), Some(ProviderId::from("/archive/Taxes/a.eml")))]).unwrap();
        let places = store.message_places(&offline.id).unwrap();
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].provider_id.as_ref().map(|p| p.0.as_str()), Some("/archive/Taxes/a.eml"));
        assert_eq!(places[0].label_ids, vec![LabelId::from("offline-folder:taxes")]);
        let op = store.apply_change(&offline.id, LocalChange::SetRead { message_ids: vec![MessageId::from("offline:1")], read: true }).unwrap();
        assert_eq!(op.state, OperationState::Applied);
        assert_eq!(store.pending_count(&offline.id).unwrap(), 0);
        assert!(store.message(&MessageId::from("offline:1")).unwrap().unwrap().is_read);
        store.apply_change(&offline.id, LocalChange::DeleteForever { message_ids: vec![MessageId::from("offline:1")], folder: None }).unwrap();
        assert_eq!(store.pending_count(&offline.id).unwrap(), 0);
        assert!(store.message_ids_of(&offline.id).unwrap().is_empty());

        // A real account's change still waits for its server.
        store.apply_change(&AccountId::from("acct-1"), LocalChange::SetRead { message_ids: vec![MessageId::from("m1")], read: true }).unwrap();
        assert_eq!(store.pending_count(&AccountId::from("acct-1")).unwrap(), 1);
    }

    #[test]
    fn focused_inbox_splits_and_respects_rules() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut promo = message("m3", "Big sale", "Everything must go", &["label-inbox"]);
        promo.from = Address::named("Shop", "deals@shop.example");
        promo.category = Some("promotions".into());
        store.upsert_messages(&[promo]).unwrap();
        let focused = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, Some(FocusTab::Focused)).unwrap();
        let other = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, Some(FocusTab::Other)).unwrap();
        assert_eq!(focused.len(), 2);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].subject, "Big sale");
        store.set_focus_rule(&acct, "DEALS@shop.example", Some(true)).unwrap();
        let other = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, Some(FocusTab::Other)).unwrap();
        assert!(other.is_empty(), "rule moves the sender to Focused");
        store.set_focus_rule(&acct, "deals@shop.example", None).unwrap();
        store.set_focus_override(&acct, &[MessageId::from("m1")], Some(false)).unwrap();
        let other = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, Some(FocusTab::Other)).unwrap();
        assert_eq!(other.len(), 2);
        assert_eq!(store.view_count(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), Some(FocusTab::Focused)).unwrap(), 1);
    }

    #[test]
    fn focused_inbox_move_learns_the_visible_incoming_sender() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlook.sqlite");
        let store = Store::open(&path).unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let promotion = |id, sender| {
            let mut msg = message(id, "Sale", "A new offer", &["label-inbox"]);
            msg.from = Address::named("Shop", sender);
            msg.category = Some("promotions".into());
            msg
        };
        let picked = promotion("sale", "DEALS@shop.example");
        let mut reply = message("reply", "Re: Sale", "Thanks", &["label-sent"]);
        reply.conversation_id = picked.conversation_id.clone();
        reply.is_outgoing = true;
        reply.date = picked.date + 1;
        let mut trashed = message("trashed", "Old notice", "Discarded", &["label-trash"]);
        trashed.conversation_id = picked.conversation_id.clone();
        trashed.date = picked.date + 2;
        store.upsert_messages(&[picked.clone(), reply, trashed]).unwrap();
        let shows = |index: &MailIndex, tab, id: &ConversationId| {
            index.conversations("jason@example.com", &inbox, ListFilter::All, Some(tab))
                .iter()
                .any(|c| &c.id == id)
        };

        let mut index = store.mail_index(&acct).unwrap();
        assert!(shows(&index, FocusTab::Other, &picked.conversation_id));
        let sender = index.focus_sender(&picked.conversation_id, &inbox).unwrap().email.clone();
        assert_eq!(sender, picked.from.email);
        let ids = index.message_ids_in(&picked.conversation_id);
        index.set_focus_override(&ids, Some(true));
        index.set_focus_rule(&sender, Some(true));
        assert!(shows(&index, FocusTab::Focused, &picked.conversation_id));
        assert!(!shows(&index, FocusTab::Other, &picked.conversation_id));

        store.set_focus_override_and_rule(&acct, &ids, Some(true), Some(&sender)).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let later = promotion("later", "deals@shop.example");
        let another = promotion("another", "offers@shop.example");
        store.upsert_messages(&[later.clone(), another.clone()]).unwrap();
        let index = store.mail_index(&acct).unwrap();
        assert!(shows(&index, FocusTab::Focused, &picked.conversation_id));
        assert!(shows(&index, FocusTab::Focused, &later.conversation_id));
        assert!(shows(&index, FocusTab::Other, &another.conversation_id));
        assert_eq!(store.focus_rules(&acct).unwrap(), vec![FocusRule { email: sender.to_ascii_lowercase(), focused: true }]);
    }

    #[test]
    fn series_edits_and_deletes_follow_the_scope() {
        let store = Store::open_in_memory().unwrap();
        let acct = AccountId::from("acct");
        store.upsert_account(&Account { id: acct.clone(), provider: ProviderKind::Sample, display_name: "Me".into(), email: "me@example.com".into(), created_at: 0 }).unwrap();
        let cal = Calendar { id: CalendarId::from("acct:cal"), account_id: acct.clone(), provider_id: None, name: "Cal".into(), color: None, is_primary: true, can_edit: true, visible: true, sort_order: 0, default_reminders: vec![] };
        store.replace_calendars(&acct, &[cal.clone()]).unwrap();
        let day = 86_400_000;
        let instance = |n: i64| Event {
            id: EventId(format!("acct:cal:m_{n}")), account_id: acct.clone(), calendar_id: cal.id.clone(), provider_id: Some(ProviderId(format!("m_{n}"))), ical_uid: None,
            summary: "Standup".into(), description: None, location: None, start: n * day + 9 * 3_600_000, end: n * day + 9 * 3_600_000 + 1_800_000, all_day: false,
            status: EventStatus::Confirmed, organizer: None, attendees: vec![], html_link: None, conference_url: None, recurring_event_id: Some("m".into()), updated: 0,
            event_type: None, color: None, reminders: None, original_start: Some(n * day + 9 * 3_600_000), wants_conference: false, pending: false,
        };
        store.upsert_events(&[instance(1), instance(2), instance(3), instance(4)]).unwrap();
        // Rename and shift the third one by an hour, for it and everything after.
        let mut edited = instance(3);
        edited.summary = "Sync".into();
        edited.start += 3_600_000;
        edited.end += 3_600_000;
        let op = store.apply_series_change(&acct, &edited, RecurrenceScope::Following).unwrap();
        assert!(matches!(op.kind, OperationKind::UpdateEvent { scope: RecurrenceScope::Following, .. }));
        let all = store.events_between(&acct, 0, 10 * day).unwrap();
        let by = |n: i64| all.iter().find(|e| e.provider_id.as_ref().unwrap().0 == format!("m_{n}")).unwrap().clone();
        assert_eq!(by(2).summary, "Standup");
        assert_eq!(by(4).summary, "Sync");
        assert_eq!(by(4).start, instance(4).start + 3_600_000);
        // Delete all: every occurrence goes, one operation carries the series id.
        let op = store.delete_event_locally_scoped(&acct, &by(2), RecurrenceScope::All).unwrap();
        assert!(matches!(op.kind, OperationKind::DeleteEvent { scope: RecurrenceScope::All, recurring_event_id: Some(_), .. }));
        assert!(store.events_between(&acct, 0, 10 * day).unwrap().is_empty());
    }

    #[test]
    fn calendar_round_trip_and_pending_flags() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let cal = Calendar {
            id: CalendarId::from("acct-1:cal:primary"),
            account_id: acct.clone(),
            provider_id: Some(ProviderId::from("primary")),
            name: "Jason".into(),
            color: Some("#9fe1e7".into()),
            is_primary: true,
            can_edit: true,
            visible: true,
            sort_order: 0,
            default_reminders: vec![10],
        };
        store.replace_calendars(&acct, &[cal.clone()]).unwrap();
        store.set_calendar_visible(&acct, &cal.id, false).unwrap();
        let mut hidden = cal.clone();
        hidden.name = "Jason Alexander".into();
        store.replace_calendars(&acct, &[hidden]).unwrap();
        assert!(!store.calendars(&acct).unwrap()[0].visible, "visibility survives provider refresh");
        store.set_calendar_visible(&acct, &cal.id, true).unwrap();
        let event = Event {
            id: EventId::from("acct-1:cal:primary:e1"),
            account_id: acct.clone(),
            calendar_id: cal.id.clone(),
            provider_id: Some(ProviderId::from("e1")),
            ical_uid: Some("e1@google.com".into()),
            summary: "Design review".into(),
            description: None,
            location: Some("Room 4".into()),
            start: 1_000_000,
            end: 1_000_000 + 3_600_000,
            all_day: false,
            status: EventStatus::Confirmed,
            organizer: Some(Address::named("Maya Chen", "maya@northstar.example")),
            attendees: vec![Attendee { email: "jason@example.com".into(), name: None, response: ResponseStatus::NeedsAction, is_self: true, is_organizer: false, optional: false }],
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
        store.upsert_events(&[event.clone()]).unwrap();
        assert_eq!(store.event_by_ical_uid(&acct, "e1@google.com").unwrap().unwrap().id, event.id);
        assert_eq!(store.events_starting_between(&acct, 0, 2_000_000).unwrap().len(), 1);
        assert_eq!(store.calendars(&acct).unwrap()[0].default_reminders, vec![10]);
        let found = store.events_between(&acct, 0, 2_000_000).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].is_invitation());
        assert!(store.events_between(&acct, 5_000_000, 6_000_000).unwrap().is_empty());
        let mut accepted = event.clone();
        accepted.attendees[0].response = ResponseStatus::Accepted;
        store.apply_event_change(&acct, &accepted, OperationKind::RespondToEvent { event_id: event.id.clone(), response: ResponseStatus::Accepted }).unwrap();
        let found = store.events_between(&acct, 0, 2_000_000).unwrap();
        assert_eq!(found[0].my_response(), Some(ResponseStatus::Accepted));
        assert!(found[0].pending);
        store.delete_event_locally(&acct, &event).unwrap();
        assert!(store.pending_event_ids(&acct).unwrap().contains(&event.id), "a locally deleted event is protected until replayed");
        assert!(store.event(&event.id).unwrap().is_none());
        assert_eq!(store.pending_count(&acct).unwrap(), 2);
    }

    #[test]
    fn trash_and_untrash_round_trip() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        store.apply_change(&acct, LocalChange::Trash { message_ids: vec![MessageId::from("m1")] }).unwrap();
        let trash = store.conversations(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Trash), ListFilter::All, None).unwrap();
        assert_eq!(trash.len(), 1);
        assert_eq!(store.view_count(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), None).unwrap(), 1);
        store.apply_change(&acct, LocalChange::Untrash { message_ids: vec![MessageId::from("m1")] }).unwrap();
        assert_eq!(store.view_count(&acct, "jason@example.com", &MailboxView::Kind(LabelKind::Inbox), None).unwrap(), 2);
    }

    #[test]
    fn server_settings_round_trip_and_cascade() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        assert!(store.servers(&acct).unwrap().is_none());
        let servers = MailServers {
            incoming: ServerEndpoint::new("imap.example.com", 993, Security::Tls, "jason@example.com"),
            outgoing: ServerEndpoint::new("smtp.example.com", 587, Security::StartTls, "jason@example.com"),
            pop3: None,
            imap: Some(ImapPolicy::default()),
            oauth: None,
        };
        store.set_servers(&acct, &servers).unwrap();
        assert_eq!(store.servers(&acct).unwrap(), Some(servers.clone()));
        let changed = MailServers { pop3: Some(Pop3Policy { delete_after_days: Some(30), ..Default::default() }), ..servers };
        store.set_servers(&acct, &changed).unwrap();
        assert_eq!(store.servers(&acct).unwrap().unwrap().pop3.unwrap().delete_after_days, Some(30));
        store.delete_account(&acct).unwrap();
        assert!(store.servers(&acct).unwrap().is_none(), "settings go with the account");
    }

    #[test]
    fn local_primary_is_pop3_only() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        assert!(!store.is_local_primary(&AccountId::from("acct-1")).unwrap());
        let pop = Account { id: AccountId::from("pop3:j"), provider: ProviderKind::Pop3, ..account() };
        store.upsert_account(&pop).unwrap();
        assert!(store.is_local_primary(&pop.id).unwrap());
        assert!(!store.is_local_primary(&AccountId::from("nobody")).unwrap());
    }

    #[test]
    fn local_primary_accounts_keep_their_flags_when_a_message_is_served_again() {
        let store = Store::open_in_memory().unwrap();
        let pop = Account { id: AccountId::from("pop3:j"), provider: ProviderKind::Pop3, ..account() };
        store.upsert_account(&pop).unwrap();
        for (kind, name) in [(LabelKind::Inbox, "Inbox"), (LabelKind::Trash, "Trash")] {
            store.upsert_label(&Label { id: LabelId::from(format!("pop3:j:{}", kind.as_key()).as_str()), account_id: pop.id.clone(), kind, name: name.into(), provider_id: None, color: None, sort_order: 0 }).unwrap();
        }
        let mut m = message("pop3:j:m1", "Hello", "Body", &[]);
        m.account_id = pop.id.clone();
        m.label_ids = [LabelId::from("pop3:j:inbox")].into_iter().collect();
        store.merge_remote_messages(&[m.clone()], &BTreeSet::new()).unwrap();
        let mut read = store.message(&m.id).unwrap().unwrap();
        read.is_read = true;
        read.is_starred = true;
        read.label_ids = [LabelId::from("pop3:j:trash")].into_iter().collect();
        store.upsert_messages(&[read]).unwrap();
        store.merge_remote_messages(&[m.clone()], &BTreeSet::new()).unwrap();
        let again = store.message(&m.id).unwrap().unwrap();
        assert!(again.is_read && again.is_starred, "the provider's unread copy did not reset the local state");
        assert_eq!(again.label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["pop3:j:trash"]);

        // A cache account (Gmail-like) takes the provider's flags as before.
        store.upsert_account(&account()).unwrap();
        let m2 = message("acct-1:m2", "Hi", "Body", &[]);
        store.merge_remote_messages(&[m2.clone()], &BTreeSet::new()).unwrap();
        let mut read = store.message(&m2.id).unwrap().unwrap();
        read.is_read = true;
        store.upsert_messages(&[read]).unwrap();
        store.merge_remote_messages(&[m2.clone()], &BTreeSet::new()).unwrap();
        assert!(!store.message(&m2.id).unwrap().unwrap().is_read);
    }

    #[test]
    fn pop3_seen_rows_round_trip_and_backup_reopens() {
        let store = Store::open_in_memory().unwrap();
        let pop = Account { id: AccountId::from("pop3:j"), provider: ProviderKind::Pop3, ..account() };
        store.upsert_account(&pop).unwrap();
        let rows = vec![Pop3Seen { uidl: "b".into(), seen_at: 2, deleted_on_server: true }, Pop3Seen { uidl: "a".into(), seen_at: 1, deleted_on_server: false }];
        store.replace_pop3_seen(&pop.id, &rows).unwrap();
        let back = store.pop3_seen(&pop.id).unwrap();
        assert_eq!(back.iter().map(|r| (r.uidl.as_str(), r.seen_at, r.deleted_on_server)).collect::<Vec<_>>(), vec![("a", 1, false), ("b", 2, true)]);
        store.replace_pop3_seen(&pop.id, &rows[..1]).unwrap();
        assert_eq!(store.pop3_seen(&pop.id).unwrap().len(), 1);
        assert!(store.pop3_seen(&AccountId::from("nobody")).unwrap().is_empty());

        let dir = std::env::temp_dir().join(format!("overlook-store-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("overlook.sqlite");
        store.backup_to(&copy).unwrap();
        let reopened = Store::open(&copy).unwrap();
        assert_eq!(reopened.accounts().unwrap().len(), 1);
        assert_eq!(reopened.pop3_seen(&pop.id).unwrap().len(), 1);
        // A second backup over the same file replaces it.
        store.backup_to(&copy).unwrap();
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v11_tables_accept_folder_and_pop3_rows() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        store
            .with_conn(|c| {
                c.execute("INSERT INTO imap_folders(account_id, path, uidvalidity, highest_uid, delimiter, special_use) VALUES('acct-1','INBOX',17,42,'/','\\Inbox')", [])?;
                c.execute("INSERT INTO pop3_seen(account_id, uidl, seen_at) VALUES('acct-1','UIDL-1',5)", [])?;
                Ok(())
            })
            .unwrap();
        store.delete_account(&AccountId::from("acct-1")).unwrap();
        let (folders, seen): (i64, i64) = store
            .with_conn(|c| Ok((c.query_row("SELECT COUNT(*) FROM imap_folders", [], |r| r.get(0))?, c.query_row("SELECT COUNT(*) FROM pop3_seen", [], |r| r.get(0))?)))
            .unwrap();
        assert_eq!((folders, seen), (0, 0), "cursor rows cascade with the account");
    }

    #[test]
    fn imap_folder_rows_round_trip() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let rows = vec![
            ImapFolder { path: "INBOX".into(), uidvalidity: Some(17), highest_uid: 42, highest_modseq: None, delimiter: Some("/".into()), special_use: None, subscribed: true },
            ImapFolder { path: "Sent".into(), uidvalidity: Some(18), highest_uid: 3, highest_modseq: Some(900), delimiter: Some("/".into()), special_use: Some("\\Sent".into()), subscribed: false },
        ];
        store.replace_imap_folders(&acct, &rows).unwrap();
        assert_eq!(store.imap_folders(&acct).unwrap(), rows);
        store.replace_imap_folders(&acct, &rows[1..]).unwrap();
        assert_eq!(store.imap_folders(&acct).unwrap().len(), 1, "replaced, not appended");
        assert!(store.imap_folders(&AccountId::from("nobody")).unwrap().is_empty());
    }

    #[test]
    fn header_only_refresh_keeps_snippet_and_invitation() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let mut full = message("h1", "Invite", "You are invited", &["label-inbox"]);
        full.invitation = overlook_core::ics::parse_invitation("BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:ev1\r\nSUMMARY:Standup\r\nDTSTART:20261014T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        assert!(full.invitation.is_some());
        store.merge_remote_messages(&[full.clone()], &BTreeSet::new()).unwrap();
        let mut headers_only = full.clone();
        headers_only.body = Body::default();
        headers_only.snippet = String::new();
        headers_only.invitation = None;
        headers_only.is_read = true;
        store.merge_remote_messages(&[headers_only], &BTreeSet::new()).unwrap();
        let stored = store.message(&full.id).unwrap().unwrap();
        assert!(stored.is_read, "flags come from the refresh");
        assert_eq!(stored.body, full.body);
        assert_eq!(stored.snippet, full.snippet);
        assert_eq!(stored.invitation, full.invitation);
    }

    #[test]
    fn references_persist_and_message_ids_resolve() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut root = message("r1", "Plan", "root", &["label-inbox"]);
        root.rfc_message_id = Some("<root@x>".into());
        root.provider_id = Some(ProviderId("INBOX\u{1f}7\u{1f}100".into()));
        root.conversation_id = ConversationId::from("conv-root");
        let mut reply = message("r2", "Re: Plan", "reply", &["label-inbox"]);
        reply.rfc_message_id = Some("<reply@x>".into());
        reply.in_reply_to = Some("<root@x>".into());
        reply.references = vec!["<grandparent@x>".into(), "<root@x>".into()];
        reply.conversation_id = ConversationId::from("conv-root");
        reply.date = 2_000_000;
        let mut sent_copy = message("r3", "Plan", "root", &["label-sent"]);
        sent_copy.rfc_message_id = Some("<root@x>".into());
        sent_copy.provider_id = Some(ProviderId("Sent\u{1f}3\u{1f}9".into()));
        sent_copy.conversation_id = ConversationId::from("conv-root");
        sent_copy.date = 999;
        store.upsert_messages(&[root, reply, sent_copy]).unwrap();

        assert_eq!(store.message(&MessageId::from("r2")).unwrap().unwrap().references, vec!["<grandparent@x>".to_owned(), "<root@x>".to_owned()]);
        assert!(store.message(&MessageId::from("r1")).unwrap().unwrap().references.is_empty());

        let both = store.messages_by_rfc_id(&acct, "<root@x>").unwrap();
        assert_eq!(both.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["r1", "r3"], "newest first");
        assert_eq!(store.message_by_rfc_id(&acct, "<root@x>").unwrap().unwrap().id.as_str(), "r1");
        assert!(store.message_by_rfc_id(&acct, "<missing@x>").unwrap().is_none());
        assert_eq!(store.message_id_for_provider_id(&acct, &ProviderId("Sent\u{1f}3\u{1f}9".into())).unwrap(), Some(MessageId::from("r3")));
        assert!(store.message_id_for_provider_id(&acct, &ProviderId("nope".into())).unwrap().is_none());

        // Threading lookup: by own id, by being replied to, and by appearing in References.
        assert_eq!(store.conversation_for_rfc_id(&acct, "<reply@x>").unwrap(), Some(ConversationId::from("conv-root")));
        assert_eq!(store.conversation_for_rfc_id(&acct, "<grandparent@x>").unwrap(), Some(ConversationId::from("conv-root")));
        assert_eq!(store.conversation_for_rfc_id(&acct, "<grand%@x>").unwrap(), None, "LIKE wildcards are escaped");
        assert_eq!(store.conversation_for_rfc_id(&acct, "<nobody@x>").unwrap(), None);

        // Folder contents by provider id.
        let inbox = store.provider_ids_for_label(&LabelId::from("label-inbox")).unwrap();
        assert_eq!(inbox, vec![ProviderId("INBOX\u{1f}7\u{1f}100".into())], "r2 has no provider id and is skipped");
        assert_eq!(store.provider_ids_for_label(&LabelId::from("label-sent")).unwrap().len(), 1);
    }

    #[test]
    fn provider_id_changes_move_the_message() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut m = message("mv", "Moving", "body", &["label-inbox"]);
        m.provider_id = Some(ProviderId("INBOX\u{1f}7\u{1f}5".into()));
        store.upsert_messages(&[m]).unwrap();
        store
            .apply_provider_id_changes(&[
                (MessageId::from("mv"), ProviderId("Projects\u{1f}2\u{1f}31".into()), LabelId::from("label-user")),
                (MessageId::from("ghost"), ProviderId("x".into()), LabelId::from("label-user")),
            ])
            .unwrap();
        let moved = store.message(&MessageId::from("mv")).unwrap().unwrap();
        assert_eq!(moved.provider_id.as_ref().unwrap().as_str(), "Projects\u{1f}2\u{1f}31");
        assert_eq!(moved.label_ids.iter().map(|l| l.as_str()).collect::<Vec<_>>(), vec!["label-user"]);
        assert!(store.message_id_for_provider_id(&acct, &ProviderId("INBOX\u{1f}7\u{1f}5".into())).unwrap().is_none());
    }

    #[test]
    fn merge_keeps_local_conversation_for_header_only_refresh() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let mut m = message("t1", "Threaded", "body", &["label-inbox"]);
        m.conversation_id = ConversationId::from("conv-threaded");
        store.upsert_messages(&[m.clone()]).unwrap();
        let mut refresh = m.clone();
        refresh.conversation_id = ConversationId(String::new());
        refresh.body = Body::default();
        refresh.is_read = true;
        store.merge_remote_messages(&[refresh], &BTreeSet::new()).unwrap();
        let stored = store.message(&MessageId::from("t1")).unwrap().unwrap();
        assert_eq!(stored.conversation_id.as_str(), "conv-threaded");
        assert!(stored.is_read && stored.body.is_cached());
    }

    #[test]
    fn fts_triggers_track_subject_body_deletes_and_strip_nul() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");

        // Initial search matches subject and body.
        assert_eq!(store.search(&acct, "launch").unwrap(), vec![MessageId::from("m1")]);
        assert_eq!(store.search(&acct, "materials").unwrap(), vec![MessageId::from("m1")]);
        // NUL and quotes in search query are stripped cleanly instead of failing.
        assert_eq!(store.search(&acct, "\"launch\0\" mater\0ials").unwrap(), vec![MessageId::from("m1")]);
        assert!(store.search(&acct, "\0 \"\"").unwrap().is_empty());

        // Flag-only update keeps FTS working cleanly.
        let mut flag_only = store.message(&MessageId::from("m1")).unwrap().unwrap();
        flag_only.is_read = true;
        store.merge_remote_messages(&[flag_only], &BTreeSet::new()).unwrap();
        assert_eq!(store.search(&acct, "materials").unwrap(), vec![MessageId::from("m1")]);

        // Subject-only update replaces indexed subject while retaining body search_text.
        assert_eq!(store.search(&acct, "creative").unwrap(), vec![MessageId::from("m1")]);
        let mut re_subj = store.message(&MessageId::from("m1")).unwrap().unwrap();
        re_subj.subject = "Zebra kickoff".into();
        store.upsert_messages(&[re_subj]).unwrap();
        assert!(store.search(&acct, "creative").unwrap().is_empty());
        assert_eq!(store.search(&acct, "zebra").unwrap(), vec![MessageId::from("m1")]);
        assert_eq!(store.search(&acct, "materials").unwrap(), vec![MessageId::from("m1")]);

        // Body-only update replaces indexed body while retaining subject.
        let mut re_body = store.message(&MessageId::from("m1")).unwrap().unwrap();
        re_body.body.text = Some("Telescope calibration complete.".into());
        store.upsert_messages(&[re_body]).unwrap();
        assert!(store.search(&acct, "materials").unwrap().is_empty());
        assert_eq!(store.search(&acct, "telescope").unwrap(), vec![MessageId::from("m1")]);
        assert_eq!(store.search(&acct, "zebra").unwrap(), vec![MessageId::from("m1")]);

        // Deleting a message removes it from FTS5.
        assert_eq!(store.delete_messages(&[MessageId::from("m1")]).unwrap(), 1);
        assert!(store.search(&acct, "telescope").unwrap().is_empty());
        assert!(store.search(&acct, "zebra").unwrap().is_empty());

        // Deleting an account cleans up FTS5 entries too.
        assert_eq!(store.search(&acct, "trail").unwrap(), vec![MessageId::from("m2")]);
        store.delete_account(&acct).unwrap();
        let fts_left: i64 = store.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))?)).unwrap();
        assert_eq!(fts_left, 0);
    }

    #[test]
    fn has_cached_body_and_cached_body_provider_ids_check_without_loading_blobs() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut text_only = message("b1", "T", "hello", &["label-inbox"]);
        text_only.provider_id = Some(ProviderId("p-text".into()));
        let mut html_only = message("b2", "H", "", &["label-inbox"]);
        html_only.provider_id = Some(ProviderId("p-html".into()));
        html_only.body = Body { text: None, html: Some("<p>hi</p>".into()) };
        let mut header_only = message("b3", "E", "", &["label-inbox"]);
        header_only.provider_id = Some(ProviderId("p-empty".into()));
        header_only.body = Body::default();
        store.upsert_messages(&[text_only, html_only, header_only]).unwrap();

        let p_text = ProviderId("p-text".into());
        let p_html = ProviderId("p-html".into());
        let p_empty = ProviderId("p-empty".into());
        let p_missing = ProviderId("p-missing".into());

        assert!(store.has_cached_body(&acct, &p_text).unwrap());
        assert!(store.has_cached_body(&acct, &p_html).unwrap());
        assert!(!store.has_cached_body(&acct, &p_empty).unwrap());
        assert!(!store.has_cached_body(&acct, &p_missing).unwrap());
        assert!(!store.has_cached_body(&AccountId::from("other"), &p_text).unwrap());

        assert!(store.cached_body_provider_ids(&acct, &[]).unwrap().is_empty());
        let cached = store.cached_body_provider_ids(&acct, &[p_text.clone(), p_html.clone(), p_empty, p_missing]).unwrap();
        assert_eq!(cached, HashSet::from([p_text, p_html]));
    }

    #[test]
    fn conversation_for_rfc_id_uses_message_references_index_and_updates_on_upsert() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut m = message("ref1", "Sub", "body", &["label-inbox"]);
        m.conversation_id = ConversationId::from("conv-a");
        m.in_reply_to = Some("<parent@x>".into());
        m.references = vec!["<anc1@x>".into(), "<anc2@x>".into()];
        store.upsert_messages(&[m.clone()]).unwrap();

        assert_eq!(store.conversation_for_rfc_id(&acct, "<parent@x>").unwrap(), Some(ConversationId::from("conv-a")));
        assert_eq!(store.conversation_for_rfc_id(&acct, "<anc1@x>").unwrap(), Some(ConversationId::from("conv-a")));
        assert_eq!(store.conversation_for_rfc_id(&acct, "<anc2@x>").unwrap(), Some(ConversationId::from("conv-a")));

        // Updating references replaces old entries in message_references.
        m.references = vec!["<anc2@x>".into(), "<anc3@x>".into()];
        store.upsert_messages(&[m]).unwrap();
        assert_eq!(store.conversation_for_rfc_id(&acct, "<anc1@x>").unwrap(), None);
        assert_eq!(store.conversation_for_rfc_id(&acct, "<anc3@x>").unwrap(), Some(ConversationId::from("conv-a")));

        // Verify query plans use indexes rather than full table scans.
        let plan_ref: String = store.with_read(|c| {
            let mut stmt = c.prepare("EXPLAIN QUERY PLAN SELECT m.conversation_id FROM message_references r JOIN messages m ON m.id = r.message_id WHERE r.account_id=?1 AND r.rfc_id=?2 ORDER BY m.date DESC LIMIT 1")?;
            let rows: Vec<String> = stmt.query_map(params!["acct-1", "<anc3@x>"], |r| r.get(3))?.collect::<std::result::Result<_, _>>()?;
            Ok(rows.join(" | "))
        }).unwrap();
        assert!(plan_ref.contains("SEARCH r USING PRIMARY KEY"), "unexpected plan: {plan_ref}");

        let plan_reply: String = store.with_read(|c| {
            let mut stmt = c.prepare("EXPLAIN QUERY PLAN SELECT conversation_id, date FROM messages WHERE account_id=?1 AND in_reply_to=?2 AND in_reply_to IS NOT NULL ORDER BY date DESC LIMIT 1")?;
            let rows: Vec<String> = stmt.query_map(params!["acct-1", "<parent@x>"], |r| r.get(3))?.collect::<std::result::Result<_, _>>()?;
            Ok(rows.join(" | "))
        }).unwrap();
        assert!(plan_reply.contains("messages_in_reply_to"), "unexpected plan: {plan_reply}");

        let plan_rfc: String = store.with_read(|c| {
            let mut stmt = c.prepare("EXPLAIN QUERY PLAN SELECT conversation_id, date FROM messages WHERE account_id=?1 AND rfc_message_id=?2 ORDER BY +date DESC LIMIT 1")?;
            let rows: Vec<String> = stmt.query_map(params!["acct-1", "<parent@x>"], |r| r.get(3))?.collect::<std::result::Result<_, _>>()?;
            Ok(rows.join(" | "))
        }).unwrap();
        assert!(plan_rfc.contains("messages_rfc_id"), "unexpected plan: {plan_rfc}");

        // Deleting message cascades message_references.
        store.delete_messages(&[MessageId::from("ref1")]).unwrap();
        assert_eq!(store.conversation_for_rfc_id(&acct, "<anc3@x>").unwrap(), None);
    }

    #[test]
    fn file_backed_backup_is_atomic_and_preserves_existing_backup_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("main.sqlite");
        let backup_path = dir.path().join("backup.sqlite");
        let store = Store::open(&db_path).unwrap();
        seeded(&store);

        // First backup from a file-backed store (uses dedicated read-only connection).
        store.backup_to(&backup_path).unwrap();
        let reopened = Store::open(&backup_path).unwrap();
        assert_eq!(reopened.message_count(&AccountId::from("acct-1")).unwrap(), 2);
        drop(reopened);

        // Overwrite backup atomically after a new write.
        store.upsert_messages(&[message("m3", "Third", "Body 3", &["label-inbox"])]).unwrap();
        store.backup_to(&backup_path).unwrap();
        let reopened = Store::open(&backup_path).unwrap();
        assert_eq!(reopened.message_count(&AccountId::from("acct-1")).unwrap(), 3);
        drop(reopened);

        // Failed backup to a nonexistent directory must fail cleanly without leaving temp files.
        let bad_target = dir.path().join("no-such-dir").join("backup.sqlite");
        assert!(store.backup_to(&bad_target).is_err());

        // Failed rename over a directory must clean up temp file and leave directory untouched.
        let dir_target = dir.path().join("existing-dir");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(store.backup_to(&dir_target).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp backup files must be cleaned up on error");
    }

    #[test]
    fn draft_ops_use_exact_json_match_and_clean_failed_and_uncertain_on_delete() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        let mut d_wild = Draft::new(acct.clone(), DraftKind::New, 1);
        d_wild.id = DraftId::from("d_%_1");
        d_wild.to = vec![Address::named("Maya", "maya@northstar.example")];
        let mut d_other = Draft::new(acct.clone(), DraftKind::New, 2);
        d_other.id = DraftId::from("d_x_1");
        d_other.to = vec![Address::named("Maya", "maya@northstar.example")];

        let op_wild = store.queue_send(&d_wild).unwrap();
        let _op_other = store.queue_send(&d_other).unwrap();
        assert_eq!(store.pending_count(&acct).unwrap(), 2);

        // Mark d_wild failed and delete it: must remove d_wild's failed op WITHOUT matching d_other via `%`/`_`.
        store.set_operation_state(&op_wild.id, OperationState::Failed, Some("err")).unwrap();
        store.delete_draft(&acct, &d_wild.id).unwrap();
        let remaining = store.pending_operations(&acct).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].kind, OperationKind::SendDraft { draft_id: d_other.id.clone() });

        // Uncertain send op is also cleaned up on delete_draft.
        store.set_operation_state(&remaining[0].id, OperationState::Uncertain, Some("lost")).unwrap();
        store.delete_draft(&acct, &d_other.id).unwrap();
        assert_eq!(store.pending_count(&acct).unwrap(), 0);
    }

    #[test]
    fn row_to_operation_rejects_unknown_state_and_open_propagates_dir_error() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        store.with_tx(|tx| {
            tx.execute(
                "INSERT INTO pending_operations(id, account_id, seq, kind_json, state, created_at, updated_at)
                 VALUES('op-weird', ?1, 1, '{\"op\":\"archive\",\"message_ids\":[\"m1\"]}', 'mystery-state', 1, 1)",
                [&acct.0],
            )?;
            Ok(())
        }).unwrap();
        assert!(store.pending_operations(&acct).is_err(), "unknown OperationState must not silently default to Pending");

        // Store::open propagates create_dir_all errors when parent path is a regular file.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        assert!(Store::open(&blocker.join("db.sqlite")).is_err());
    }

    #[test]
    fn contacts_queries_sent_recipients_and_draft_guard_poison_recovery() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        seeded(&store);
        let acct = AccountId::from("acct-1");

        let mut c1 = Contact {
            id: "c1".into(),
            account_id: acct.clone(),
            email: "alice@example.com".into(),
            emails: vec!["alice@example.com".into(), "ali.alt@example.com".into()],
            name: Some("Alice Wonder".into()),
            in_address_book: true,
            updated: 1,
            ..Default::default()
        };
        let c2 = Contact {
            id: "c2".into(),
            account_id: acct.clone(),
            email: "ali.alt@example.com".into(),
            emails: vec!["ali.alt@example.com".into()],
            name: Some("Auto".into()),
            in_address_book: false,
            updated: 1,
            ..Default::default()
        };
        store.replace_contacts(&acct, &[c1.clone(), c2]).unwrap();
        // Secondary email lookup still prefers address-book entry c1 over non-address-book c2.
        assert_eq!(store.contact(&acct, "ALI.ALT@example.com").unwrap().unwrap().id, "c1");
        assert_eq!(store.contacts_matching(&acct, "won", 5).unwrap().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["c1"]);
        assert!(store.contacts_matching(&acct, "   ", 5).unwrap().is_empty());

        // Pending contact survives replace_contacts.
        c1.name = Some("Alice Edited".into());
        store.save_contact_locally(&acct, &c1).unwrap();
        let mut c1_remote = c1.clone();
        c1_remote.name = Some("Alice Old".into());
        c1_remote.pending = false;
        store.replace_contacts(&acct, &[c1_remote]).unwrap();
        assert_eq!(store.contact_by_id(&acct, "c1").unwrap().unwrap().name.as_deref(), Some("Alice Edited"));

        // sent_recipients only counts outgoing messages.
        let mut sent = message("out1", "Hi", "body", &["label-sent"]);
        sent.is_outgoing = true;
        sent.to = vec![Address::named("Bob", "Bob@Example.COM")];
        sent.cc = vec![Address::named("Carol", "carol@example.com")];
        store.upsert_messages(&[sent]).unwrap();
        assert_eq!(store.sent_recipients(&acct).unwrap(), HashSet::from(["bob@example.com".into(), "carol@example.com".into()]));

        // DraftEditGuard::drop recovers cleanly even if editing_drafts mutex was poisoned.
        let draft_id = DraftId::from("poison-draft");
        let guard = store.edit_draft(&draft_id);
        assert!(store.draft_is_open(&draft_id));
        let store_clone = store.clone();
        let _ = std::thread::spawn(move || {
            let _lock = store_clone.editing_drafts.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        drop(guard);
        assert!(!store.draft_is_open(&draft_id));
    }

    #[test]
    fn draft_read_receipt_defaults_false_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read-receipts.sqlite");
        let acct = account();
        let draft_id;
        {
            let store = Store::open(&path).unwrap();
            store.upsert_account(&acct).unwrap();

            let mut default_draft = Draft::new(acct.id.clone(), DraftKind::New, 10);
            default_draft.subject = "No receipt".into();
            store.save_draft(&default_draft).unwrap();
            let loaded_default = store.draft(&default_draft.id).unwrap().unwrap();
            assert!(!loaded_default.request_read_receipt);

            let mut opted_in = Draft::new(acct.id.clone(), DraftKind::New, 20);
            opted_in.subject = "With receipt".into();
            opted_in.request_read_receipt = true;
            draft_id = opted_in.id.clone();
            store.save_draft(&opted_in).unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            let mut loaded = store.draft(&draft_id).unwrap().unwrap();
            assert!(loaded.request_read_receipt, "opt-in survives database reopen");

            loaded.request_read_receipt = false;
            store.save_draft(&loaded).unwrap();
            assert!(!store.draft(&draft_id).unwrap().unwrap().request_read_receipt);
        }
    }

    #[test]
    fn message_read_receipt_persists_survives_header_refresh_and_isolates_accounts() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct1 = AccountId::from("acct-1");
        let acct2 = Account {
            id: AccountId::from("acct-2"),
            provider: ProviderKind::Sample,
            display_name: "Work".into(),
            email: "work@example.com".into(),
            created_at: 2,
        };
        store.upsert_account(&acct2).unwrap();

        let mut mdn = message("mdn-1", "Read: Contract", "This is a receipt.", &["label-inbox"]);
        mdn.date = 2_000_000;
        mdn.read_receipt = Some(
            overlook_core::read_receipt::parse_mdn(
                "Reporting-UA: mail.northstar.example; Thunderbird\r\n\
                 Final-Recipient: rfc822; maya@northstar.example\r\n\
                 Original-Message-ID: <sent-1@overlook.example>\r\n\
                 Disposition: manual-action/MDN-sent-manually; displayed\r\n",
            )
            .unwrap(),
        );
        store.upsert_messages(&[mdn.clone()]).unwrap();

        let reloaded = store.message(&MessageId::from("mdn-1")).unwrap().unwrap();
        assert_eq!(reloaded.read_receipt, mdn.read_receipt);

        // Header-only remote refresh must preserve the cached MDN metadata.
        let mut header_only = mdn.clone();
        header_only.body = Body::default();
        header_only.snippet.clear();
        header_only.read_receipt = None;
        store.merge_remote_messages(&[header_only], &BTreeSet::new()).unwrap();
        assert_eq!(
            store.message(&MessageId::from("mdn-1")).unwrap().unwrap().read_receipt,
            mdn.read_receipt
        );

        // Lookup by Original-Message-ID matches within acct-1 and never leaks to acct-2.
        let matched = store
            .read_receipts_for_message(&acct1, "sent-1@overlook.example")
            .unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].receipt_message_id, MessageId::from("mdn-1"));
        assert_eq!(
            matched[0].receipt.summary_banner(),
            "Read receipt from the recipient's mail client"
        );
        assert!(
            store
                .read_receipts_for_message(&acct2.id, "<sent-1@overlook.example>")
                .unwrap()
                .is_empty(),
            "receipts must stay isolated per account"
        );
    }

    #[test]
    fn mcp_mail_cache_search_handles_empty_whitespace_and_quote_only_queries() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        for q in ["", "   ", "\"\"", "\"   \"", "\0", "\"\0\""] {
            let res = store
                .mcp_mail_cache_search(&acct, None, None, None, McpMailSelection::Search(q))
                .expect("empty/quote-only query must not trigger fts5 syntax error");
            assert!(res.messages.is_empty(), "query {q:?} must return no hits");
            assert_eq!(res.coverage.messages_indexed, 2);
        }
    }

    #[test]
    fn search_at_handles_invalid_negated_dates_and_exact_in_filters() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        store
            .replace_labels(
                &acct,
                &[
                    label(LabelKind::Inbox, "Inbox"),
                    label(LabelKind::Sent, "Sent"),
                    label(LabelKind::Trash, "Trash"),
                    label(LabelKind::Spam, "Spam"),
                    label(LabelKind::Drafts, "Drafts"),
                    Label {
                        id: LabelId::from("label-consent"),
                        account_id: acct.clone(),
                        kind: LabelKind::User,
                        name: "Consent".into(),
                        provider_id: None,
                        color: None,
                        sort_order: 10,
                    },
                    Label {
                        id: LabelId::from("label-not-spam"),
                        account_id: acct.clone(),
                        kind: LabelKind::User,
                        name: "Not Spam".into(),
                        provider_id: None,
                        color: None,
                        sort_order: 11,
                    },
                    Label {
                        id: LabelId::from("label-inbox-backup"),
                        account_id: acct.clone(),
                        kind: LabelKind::User,
                        name: "Inbox Backup".into(),
                        provider_id: None,
                        color: None,
                        sort_order: 12,
                    },
                ],
            )
            .unwrap();

        let m_consent = message("m-consent", "Consent form", "Signed", &["label-consent"]);
        let m_not_spam = message("m-not-spam", "Legit", "Not junk", &["label-not-spam"]);
        let m_inbox_backup = message("m-backup", "Backup", "Copy", &["label-inbox-backup"]);
        let m_sent_only = message("m-sent-only", "Sent note", "Sent body", &["label-sent"]);
        store
            .upsert_messages(&[m_consent, m_not_spam, m_inbox_backup, m_sent_only])
            .unwrap();

        let now_ms = overlook_core::tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();
        for q in [
            "-after:bogus",
            "-before:notadate",
            "-on:garbage",
            "-newer_than:bogus",
            "-older_than:7日",
        ] {
            assert!(
                store.search_at(&acct, q, now_ms).unwrap().is_empty(),
                "{q} must match nothing"
            );
        }

        // Exact system-label matching avoids loose substring matches on user labels.
        assert_eq!(
            store.search_at(&acct, "in:sent", now_ms).unwrap(),
            vec![MessageId::from("m-sent-only")]
        );
        assert!(store.search_at(&acct, "in:spam", now_ms).unwrap().is_empty());
        let inbox_hits = store.search_at(&acct, "in:inbox", now_ms).unwrap();
        assert!(!inbox_hits.contains(&MessageId::from("m-backup")));
        assert!(inbox_hits.contains(&MessageId::from("m1")));

        // Snoozed conversations are excluded from in:inbox.
        store
            .snooze_conversation_at(&acct, &ConversationId::from("conv-m1"), now_ms + 100_000, now_ms)
            .unwrap();
        let inbox_after_snooze = store.search_at(&acct, "in:inbox", now_ms).unwrap();
        assert!(!inbox_after_snooze.contains(&MessageId::from("m1")));
        assert!(inbox_after_snooze.contains(&MessageId::from("m2")));

        // `in:archive` excludes Sent-only mail; includes user-labeled non-Inbox/Sent on Gmail;
        // excludes user-labeled mail when a dedicated provider-backed Archive folder exists.
        let gmail_archive = store.search_at(&acct, "in:archive", now_ms).unwrap();
        assert!(!gmail_archive.contains(&MessageId::from("m-sent-only")));
        assert!(gmail_archive.contains(&MessageId::from("m-consent")));

        store
            .upsert_label(&Label {
                id: LabelId::from("label-archive"),
                account_id: acct.clone(),
                kind: LabelKind::Archive,
                name: "Archive".into(),
                provider_id: Some(ProviderId::from("Archive")),
                color: None,
                sort_order: 5,
            })
            .unwrap();
        let m_imap_arch = message("m-imap-arch", "Archived item", "Body", &["label-archive"]);
        store.upsert_messages(&[m_imap_arch]).unwrap();
        assert_eq!(
            store.search_at(&acct, "in:archive", now_ms).unwrap(),
            vec![MessageId::from("m-imap-arch")]
        );
    }

    #[test]
    fn conversations_matching_including_excludes_unmatched_trashed_messages() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");

        let mut kept = message("t-kept", "Quarterly plan", "Keep this", &["label-inbox"]);
        kept.conversation_id = ConversationId::from("conv-mixed");
        kept.date = 1_000_000;
        kept.is_read = true;

        let mut trashed = message("t-trashed", "Trashed update", "Should stay hidden", &["label-trash"]);
        trashed.conversation_id = ConversationId::from("conv-mixed");
        trashed.date = 2_000_000;
        trashed.is_read = false;
        trashed.attachments = vec![Attachment {
            id: AttachmentId::from("att-trash"),
            message_id: MessageId::from("t-trashed"),
            filename: "secret.pdf".into(),
            mime_type: "application/pdf".into(),
            size_bytes: 512,
            local_path: None,
            provider_id: None,
            content_id: None,
        }];

        store.upsert_messages(&[kept, trashed]).unwrap();
        let index = store.mail_index(&acct).unwrap();

        // Only `t-kept` matched: `t-trashed` must not leak date/subject/unread/attachment.
        let hits: BTreeSet<MessageId> = [MessageId::from("t-kept")].into_iter().collect();
        let all = index.conversations_matching_including(&hits, "jason@example.com", ListFilter::All, None);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].latest, 1_000_000);
        assert_eq!(all[0].subject, "Quarterly plan");
        assert!(!all[0].is_unread());
        assert!(!all[0].has_attachments);
        assert!(all[0].attachment_names.is_empty());
        assert!(index
            .conversations_matching_including(&hits, "jason@example.com", ListFilter::Unread, None)
            .is_empty());
        assert!(index
            .conversations_matching_including(&hits, "jason@example.com", ListFilter::Attachments, None)
            .is_empty());

        // When the trashed message itself matched, it IS included.
        let trash_hits: BTreeSet<MessageId> = [MessageId::from("t-trashed")].into_iter().collect();
        let matched_trash = index.conversations_matching_including(&trash_hits, "jason@example.com", ListFilter::Attachments, None);
        assert_eq!(matched_trash.len(), 1);
        assert_eq!(matched_trash[0].latest, 2_000_000);
        assert!(matched_trash[0].is_unread());
    }

    #[test]
    fn remote_sync_and_delete_label_evict_stale_snoozes() {
        let store = Store::open_in_memory().unwrap();
        seeded(&store);
        let acct = AccountId::from("acct-1");
        store
            .upsert_label(&Label {
                id: LabelId::from("label-archive"),
                account_id: acct.clone(),
                kind: LabelKind::Archive,
                name: "Archive".into(),
                provider_id: Some(ProviderId::from("Archive")),
                color: None,
                sort_order: 4,
            })
            .unwrap();
        store
            .upsert_label(&Label {
                id: LabelId::from("label-spam"),
                account_id: acct.clone(),
                kind: LabelKind::Spam,
                name: "Spam".into(),
                provider_id: Some(ProviderId::from("SPAM")),
                color: None,
                sort_order: 5,
            })
            .unwrap();

        let mk = |id: &str, conv: &str, labels: &[&str]| {
            let mut m = message(id, "Subject", "Body", labels);
            m.conversation_id = ConversationId::from(conv);
            m
        };
        let m_arch = mk("s-arch", "c-arch", &["label-inbox"]);
        let m_imap = mk("s-imap", "c-imap", &["label-inbox"]);
        let m_trash = mk("s-trash", "c-trash", &["label-inbox"]);
        let m_spam = mk("s-spam", "c-spam", &["label-inbox"]);
        let m_del = mk("s-del", "c-del", &["label-inbox", "label-user"]);
        store
            .upsert_messages(&[
                m_arch.clone(),
                m_imap.clone(),
                m_trash.clone(),
                m_spam.clone(),
                m_del.clone(),
            ])
            .unwrap();

        for conv in ["c-arch", "c-imap", "c-trash", "c-spam", "c-del"] {
            store
                .snooze_conversation_at(&acct, &ConversationId::from(conv), 90_000, 1_000)
                .unwrap();
        }

        // Remote sync moves conversations out of Inbox / into Archive, Trash, and Spam.
        let mut r_arch = m_arch;
        r_arch.label_ids.clear();
        let mut r_imap = m_imap;
        r_imap.label_ids = [LabelId::from("label-archive")].into_iter().collect();
        let mut r_trash = m_trash;
        r_trash.label_ids = [LabelId::from("label-trash")].into_iter().collect();
        let mut r_spam = m_spam;
        r_spam.label_ids = [LabelId::from("label-spam")].into_iter().collect();

        store
            .merge_remote_messages(&[r_arch, r_imap, r_trash, r_spam], &BTreeSet::new())
            .unwrap();

        for conv in ["c-arch", "c-imap", "c-trash", "c-spam"] {
            assert!(
                store.snooze_for(&acct, &ConversationId::from(conv)).unwrap().is_none(),
                "stale snooze for {conv} must be evicted on remote sync"
            );
        }
        assert!(
            store.snooze_for(&acct, &ConversationId::from("c-del")).unwrap().is_some(),
            "untouched snooze must remain"
        );

        // Deleting a folder with_messages=true must also evict snoozes for conversations deleted with it.
        store
            .delete_label(&acct, &LabelId::from("label-user"), true)
            .unwrap();
        assert!(
            store.snooze_for(&acct, &ConversationId::from("c-del")).unwrap().is_none(),
            "delete_label(..., true) must evict stale snooze"
        );
    }
}
