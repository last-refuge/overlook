//! `MailProvider` for IMAP accounts (plan milestones M2, the read path; M3, the write path
//! and sending; M5, `IDLE`, the `CONDSTORE`/`QRESYNC` fast paths and server-side search).
//!
//! - `connection`: TLS / STARTTLS / plaintext-to-localhost sessions and the error mapping.
//! - `folders`: `LIST` results as [`Label`] rows.
//! - `structure`: `BODYSTRUCTURE`-driven partial download of large messages.
//! - `uidset`: sequence sets for the cursors.
//! - `idle`: the per-account `IDLE` thread that asks for a sync when the Inbox changes.
//!
//! One connection per account serves every call, under a mutex; a dropped connection is
//! reopened once before the call reports [`ProviderError::Offline`]. The checkpoint the sync
//! engine stores is the JSON of all folder cursors ([`Checkpoint`]): per folder its
//! `UIDVALIDITY`, the highest UID seen, the `HIGHESTMODSEQ` last seen, and the UIDs
//! Overlook holds with their `\Seen` and `\Flagged` state, so `fetch_changes` can find new
//! mail, flag changes and deletions with a `UID SEARCH ALL` and a `UID FETCH (FLAGS)` per
//! folder on any server. When the server advertises `CONDSTORE`, one
//! `UID FETCH <known> (UID FLAGS) (CHANGEDSINCE <modseq>)` replaces the flag refresh; with
//! `QRESYNC` enabled, its `VANISHED` response replaces the `UID SEARCH ALL` diff for
//! deletions too, and new mail is read with `UID FETCH <highest+1>:* (UID)`.
//!
//! Server-side search is `UID SEARCH TEXT` per folder (Spam and Trash excluded), Inbox
//! first, with `CHARSET UTF-8` and a `LITERAL+` literal for non-ASCII words.
//!
//! Message identity, from the plan: local ids are `<account>:<uuid>` minted on first sight
//! (the sync engine adopts the stored id for a provider id already on disk); `provider_id`
//! is `<folder>\u{1f}<uidvalidity>\u{1f}<uid>`.
//!
//! Mailbox writes, from the plan's "IMAP operations" table: flags go through
//! `UID STORE ±FLAGS.SILENT` grouped by folder; Archive, Trash, Untrash, AddLabel and
//! RemoveLabel are moves (`UID MOVE` when advertised, else `UID COPY` + `\Deleted` +
//! `UID EXPUNGE`), whose `COPYUID` gives the new provider ids back through
//! [`AppliedChanges`]. A message that is already gone from its folder is a no-op (the next
//! change cycle removes the local row); a target folder that vanished is `Rejected`; the
//! Archive (and Trash) folder is created on demand. Every write is safe to replay: a
//! message moved by an interrupted attempt is found again in the target folder by its
//! Message-ID.
//!
//! Sending goes over SMTP ([`crate::smtp::Transport`]) with the shared [`crate::build_raw`]
//! and the deterministic [`crate::draft_message_id`]; the same bytes are then `APPEND`ed to
//! the Sent folder with `\Seen`, and `APPENDUID` names the Sent copy. When the `APPEND`
//! fails after SMTP accepted the message, the receipt still says Sent and the Sent copy is
//! built locally with a placeholder provider id ([`is_local_placeholder`]) that the sync
//! engine swaps for the server copy when one turns up. `reconcile_send` searches Sent for
//! the Message-ID; not finding it is not proof of non-delivery, so the outcome is
//! `NotDelivered` only when this process saw the failure happen before `DATA`, and
//! [`SendOutcome::Unknown`] otherwise.

mod mcp_mail_search;
pub mod connection;
pub mod folders;
pub mod idle;
pub mod structure;
pub mod uidset;

#[cfg(any(test, feature = "fake-servers"))]
pub mod fake;
#[cfg(test)]
mod tests;

use crate::mime::{headers_from_rfc822, message_from_rfc822, MessageFlags};
use crate::{draft_message_id, folder_name_problem, smtp, AppliedChanges, BoxFuture, Credential, MailProvider, MailboxSnapshot, ProviderError, RemoteChanges, RemoteState, RenamedFolder, SendContext, SendOutcome, SentReceipt};
mod drafts;
use connection::{map_error, Session};
use folders::FolderInfo;
use imap::types::{Flag, UnsolicitedResponse};
use imap_proto::types::{MailboxDatum, MessageSection, Response, ResponseCode, SectionPath, StatusAttribute, UidSetMember};
use overlook_core::time::now;
use overlook_core::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Socket connect/read/write timeout. A hung server must not stall the sync thread.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a change cycle re-reads the folder list on a server without LIST-STATUS (with
/// it, the list is what tells which folders changed, so it is read every cycle). Writes
/// made here and verifying syncs re-list at once.
const LIST_INTERVAL_MS: i64 = 60 * 60 * 1000;

/// Every nth change cycle refreshes flags in folders other than the Inbox.
const FLAG_REFRESH_EVERY: u64 = 10;

/// UIDs per `UID FETCH` command (also caps expanded `COPYUID` ranges).
const FETCH_CHUNK: usize = 400;

/// Maximum bytes downloaded in a single raw message or attachment `UID FETCH` (50 MiB).
const MAX_IMAP_FETCH_BYTES: usize = 50 * 1024 * 1024;

const SEP: char = '\u{1f}';

/// How long to wait for the Sent copy a server files by itself (Microsoft) before appending
/// one, and how often to look.
const SERVER_COPY_WAIT: Duration = Duration::from_secs(8);
const SERVER_COPY_POLL: Duration = Duration::from_secs(1);

/// Prefix of the provider id given to a Sent copy that exists only locally (the `APPEND`
/// failed after SMTP accepted the message). The sync engine adopts such a row for the
/// server copy with the same Message-ID when one appears.
const LOCAL_PLACEHOLDER: &str = "local\u{1f}";

/// The start every message provider id in the folder at `path` shares. A folder renamed
/// or moved on the server rewrites its messages' ids from the old prefix to the new.
pub fn folder_id_prefix(path: &str) -> String {
    format!("{path}{SEP}")
}

/// Whether a provider id names a locally built Sent copy rather than a server message.
pub fn is_local_placeholder(id: &ProviderId) -> bool {
    id.0.starts_with(LOCAL_PLACEHOLDER)
}

// ------------------------------------------------------------------ checkpoint

/// The sync cursor for one folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderCursor {
    /// `LabelKind` key of the label this folder maps to.
    pub kind: String,
    pub uidvalidity: u32,
    /// Highest UID ever seen in this folder; new mail has a higher UID.
    pub highest_uid: u32,
    /// `HIGHESTMODSEQ` when the folder was last read, for `CHANGEDSINCE`; 0 when the server
    /// has no `CONDSTORE` or the folder has not been read since the extension was adopted.
    pub highest_modseq: u64,
    /// UIDs Overlook holds (sequence set).
    pub known: String,
    /// Subset of `known` that carried `\Seen` when last checked.
    pub seen: String,
    /// Subset of `known` that carried `\Flagged` when last checked.
    pub flagged: String,
    pub delimiter: Option<String>,
    pub special_use: Option<String>,
    pub subscribed: bool,
    /// Listed but not yet selected (added between folder listings).
    pub fresh: bool,
    /// `UIDNEXT` and the message count when the folder was last read. With them a `STATUS`
    /// shows that nothing arrived or left without opening the folder; 0 when unknown.
    pub uid_next: u32,
    pub exists: u32,
}

/// A folder listing with each folder's `STATUS`, by path.
type ListedWithStatus = (Vec<FolderInfo>, HashMap<String, FolderStatus>);

/// Per folder: path, kind, delimiter, special use, subscribed.
type FolderShape = Vec<(String, String, Option<String>, Option<String>, bool)>;

/// A folder's state from `STATUS` (or `LIST … RETURN (STATUS …)`), without opening it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderStatus {
    pub uidvalidity: u32,
    pub uid_next: u32,
    pub exists: u32,
    /// `HIGHESTMODSEQ`; `None` when the server has no CONDSTORE.
    pub highest_modseq: Option<u64>,
}

/// Whether a folder can be skipped this cycle because `status` matches what was read last
/// time: same UIDVALIDITY, nothing new (`UIDNEXT`), nothing gone (message count) and, with
/// CONDSTORE, no flag change (`HIGHESTMODSEQ`). Without CONDSTORE flag changes are invisible
/// to `STATUS`, so the folder is read whenever its flag refresh is due (`flags_due`).
pub fn folder_unchanged(cursor: &FolderCursor, status: &FolderStatus, condstore: bool, flags_due: bool) -> bool {
    let same = !cursor.fresh && cursor.uidvalidity != 0 && cursor.uidvalidity == status.uidvalidity && cursor.uid_next != 0 && cursor.uid_next == status.uid_next && cursor.exists == status.exists;
    let flags_same = if condstore { cursor.highest_modseq != 0 && status.highest_modseq == Some(cursor.highest_modseq) } else { !flags_due };
    same && flags_same
}

impl FolderCursor {
    fn label_kind(&self) -> LabelKind {
        LabelKind::from_key(&self.kind).unwrap_or(LabelKind::User)
    }

    fn known_set(&self) -> BTreeSet<u32> {
        uidset::decode(&self.known)
    }

    fn set_flags(&mut self, known: &BTreeSet<u32>, seen: &BTreeSet<u32>, flagged: &BTreeSet<u32>) {
        self.known = uidset::encode(known);
        self.seen = uidset::encode(&seen.intersection(known).copied().collect());
        self.flagged = uidset::encode(&flagged.intersection(known).copied().collect());
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    pub version: u32,
    /// When the folder list was last read (ms since the epoch).
    pub listed_at: i64,
    /// Change cycles run so far; drives the flag refresh cadence.
    pub cycle: u64,
    pub folders: BTreeMap<String, FolderCursor>,
}

impl Checkpoint {
    pub const VERSION: u32 = 1;

    pub fn parse(text: &str) -> Result<Self, ProviderError> {
        let cp: Checkpoint = serde_json::from_str(text).map_err(|_| ProviderError::CheckpointExpired)?;
        if cp.version != Self::VERSION {
            return Err(ProviderError::CheckpointExpired);
        }
        Ok(cp)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The folder rows the app mirrors into `imap_folders`, from a checkpoint.
pub fn folder_states(checkpoint: &str) -> Vec<ImapFolder> {
    let Ok(cp) = Checkpoint::parse(checkpoint) else { return Vec::new() };
    cp.folders
        .into_iter()
        .map(|(path, c)| ImapFolder { path, uidvalidity: (c.uidvalidity != 0).then_some(c.uidvalidity), highest_uid: c.highest_uid, highest_modseq: (c.highest_modseq != 0).then_some(c.highest_modseq), delimiter: c.delimiter, special_use: c.special_use, subscribed: c.subscribed })
        .collect()
}

// -------------------------------------------------------------- message refs

/// What a message's provider id names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageRef {
    pub folder: String,
    pub uidvalidity: u32,
    pub uid: u32,
}

impl MessageRef {
    pub fn parse(id: &ProviderId) -> Option<Self> {
        let mut parts = id.0.rsplitn(3, SEP);
        let uid = parts.next()?.parse().ok()?;
        let uidvalidity = parts.next()?.parse().ok()?;
        let folder = parts.next()?.to_owned();
        Some(Self { folder, uidvalidity, uid })
    }

    pub fn provider_id(folder: &str, uidvalidity: u32, uid: u32) -> ProviderId {
        ProviderId(format!("{folder}{SEP}{uidvalidity}{SEP}{uid}"))
    }
}

// ------------------------------------------------------------------ provider

/// RFC 7888 `LITERAL-` maximum non-synchronising literal length in bytes.
pub const RFC7888_LITERAL_MINUS_MAX_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, Default)]
pub struct Capabilities {
    pub special_use: bool,
    pub move_: bool,
    pub uidplus: bool,
    /// `CONDSTORE` (or `QRESYNC`, which implies it): `CHANGEDSINCE` flag fetches work.
    pub condstore: bool,
    /// `QRESYNC` was advertised **and** enabled on this connection (`ENABLE QRESYNC`), so
    /// `VANISHED` reports deletions.
    pub qresync: bool,
    pub idle: bool,
    /// `LITERAL+` / `LITERAL-`: non-synchronising literals, used for non-ASCII search words.
    pub literal_plus: bool,
    /// `LITERAL-` advertised without `LITERAL+` (RFC 7888: non-synchronising literals capped at 4096 bytes).
    pub literal_minus_only: bool,
    /// `LIST-STATUS` (RFC 5819): one `LIST` returns every folder's `STATUS` too.
    pub list_status: bool,
}

impl Capabilities {
    /// Maximum byte length allowed for non-synchronising `{n+}` literals, or `None` if unsupported.
    pub fn non_sync_literal_limit(&self) -> Option<usize> {
        if !self.literal_plus {
            None
        } else if self.literal_minus_only {
            Some(RFC7888_LITERAL_MINUS_MAX_BYTES)
        } else {
            Some(usize::MAX)
        }
    }
}

/// The folder a connection has open.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Selected {
    path: String,
    uidvalidity: u32,
    /// `SELECT` rather than `EXAMINE`.
    writable: bool,
}

struct Conn {
    session: Option<Session>,
    selected: Option<Selected>,
    /// Set when a parse or protocol error may have left the TCP/TLS stream desynchronized.
    desynced: bool,
    caps: Capabilities,
    /// A write created a folder; the next change cycle must re-list so the checkpoint
    /// tracks it. Survives reconnects.
    relist_pending: bool,
    /// Folders renamed or moved here (old path, new path), not yet applied to a checkpoint.
    /// The next listing moves their cursors to the new paths instead of dropping them, so
    /// the folders keep what was downloaded.
    renamed: Vec<(String, String)>,
    /// The Sent folder path from the last listing, for `APPEND` and `reconcile_send`.
    sent_path: Option<String>,
    /// The Drafts folder path from the last listing, cached to avoid repeated `LIST`+`LSUB`.
    drafts_path: Option<String>,
    /// Every selectable folder from the last listing with its label kind, for search.
    folders: Vec<(String, LabelKind)>,
    /// Folders the server lists as selectable but refuses to open (Dovecot keeps the name
    /// of a deleted parent while children remain). They are shown as folder-only and left
    /// alone instead of being dropped and re-added every cycle; a verifying cycle retries.
    unopenable: HashSet<String>,
}

impl Conn {
    fn session(&mut self) -> &mut Session {
        self.session.as_mut().expect("with_session connects before use")
    }

    fn err(&mut self, e: &imap::Error) -> ProviderError {
        if connection::is_stream_error(e) {
            self.desynced = true;
        }
        map_error(e)
    }

    fn open(&mut self, path: &str, writable: bool) -> Result<imap::types::Mailbox, ProviderError> {
        self.selected = None;
        let result = if writable { self.session().select(path) } else { self.session().examine(path) };
        let mailbox = match result {
            Ok(m) => m,
            Err(e) => return Err(self.err(&e)),
        };
        self.selected = Some(Selected { path: path.to_owned(), uidvalidity: mailbox.uid_validity.unwrap_or(0), writable });
        Ok(mailbox)
    }

    /// `EXAMINE`s the folder (read-only) and returns its state. Always issued, since the
    /// callers want a fresh `UIDVALIDITY`.
    fn examine(&mut self, path: &str) -> Result<imap::types::Mailbox, ProviderError> {
        self.open(path, false)
    }

    /// `SELECT`s the folder read-write and returns its state.
    fn select(&mut self, path: &str) -> Result<imap::types::Mailbox, ProviderError> {
        self.open(path, true)
    }

    /// Makes `path` the open folder (read-only is enough), skipping the round trip when it
    /// already is. Returns `false` when its `UIDVALIDITY` is not `uidvalidity` any more or
    /// the folder is gone.
    fn examine_for(&mut self, path: &str, uidvalidity: u32) -> Result<bool, ProviderError> {
        self.open_for(path, uidvalidity, false)
    }

    /// Like [`Conn::examine_for`] but read-write, for `STORE`, `MOVE` and `EXPUNGE`.
    fn select_for(&mut self, path: &str, uidvalidity: u32) -> Result<bool, ProviderError> {
        self.open_for(path, uidvalidity, true)
    }

    fn open_for(&mut self, path: &str, uidvalidity: u32, writable: bool) -> Result<bool, ProviderError> {
        if self.selected.as_ref().is_some_and(|s| s.path == path && s.uidvalidity == uidvalidity && (s.writable || !writable)) {
            return Ok(true);
        }
        match self.open(path, writable) {
            Ok(_) => Ok(self.selected.as_ref().is_some_and(|s| s.uidvalidity == uidvalidity)),
            // The folder is gone: its messages are stale; the next change cycle cleans up.
            Err(ProviderError::Rejected(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// `UID SEARCH HEADER Message-ID` in the open folder; the lowest matching UID.
    fn find_by_message_id(&mut self, rfc_id: &str) -> Result<Option<u32>, ProviderError> {
        let clean: String = rfc_id.chars().filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n')).collect();
        let hits = match self.session().uid_search(format!("HEADER Message-ID \"{clean}\"")) {
            Ok(h) => h,
            Err(e) => return Err(self.err(&e)),
        };
        Ok(hits.into_iter().min())
    }

    /// Runs a command that may answer with `COPYUID` (`UID MOVE`, `UID COPY`) and returns
    /// the `(uidvalidity, source uids, destination uids)` it reported, if any.
    fn run_copyuid(&mut self, command: &str) -> Result<Option<(u32, Vec<u32>, Vec<u32>)>, imap::Error> {
        let (lines, _) = self.session().run(command)?;
        Ok(parse_copyuid(&lines))
    }

    /// `CREATE`s a folder; an existing folder is not an error.
    fn create_folder(&mut self, path: &str) -> Result<(), ProviderError> {
        match self.session().create(path) {
            Ok(()) => {
                info!("imap: created folder {path}");
                self.relist_pending = true;
                Ok(())
            }
            Err(imap::Error::No(no)) if no.information.to_ascii_uppercase().contains("ALREADYEXISTS") => Ok(()),
            Err(e) => Err(self.err(&e)),
        }
    }

    fn uid_search_all(&mut self) -> Result<BTreeSet<u32>, ProviderError> {
        match self.session().uid_search("ALL") {
            Ok(s) => Ok(s.into_iter().collect()),
            Err(e) => Err(self.err(&e)),
        }
    }

    /// UIDs above `highest` in the open folder (`UID FETCH <highest+1>:* (UID)`). A server
    /// answers `n:*` with its highest message even when that is below `n`, hence the filter.
    fn uids_above(&mut self, highest: u32) -> Result<BTreeSet<u32>, ProviderError> {
        let fetches = match self.session().uid_fetch(format!("{}:*", highest.saturating_add(1)), "(UID)") {
            Ok(f) => f,
            Err(e) => return Err(self.err(&e)),
        };
        Ok(fetches.iter().filter_map(|f| f.uid).filter(|u| *u > highest).collect())
    }

    /// `UID FETCH <uids> (UID FLAGS) (CHANGEDSINCE <modseq> [VANISHED])`: the UIDs whose
    /// flags changed since `modseq` (with their current `\Seen` / `\Flagged` state) and,
    /// with `vanished` (QRESYNC enabled), the UIDs of the set that were expunged.
    fn changed_since(&mut self, uids: &BTreeSet<u32>, modseq: u64, vanished: bool) -> Result<ChangedSince, ProviderError> {
        let mut out = ChangedSince::default();
        let modifier = if vanished { format!("(CHANGEDSINCE {modseq} VANISHED)") } else { format!("(CHANGEDSINCE {modseq})") };
        for chunk in uidset::chunks(uids, FETCH_CHUNK) {
            let fetches = match self.session().uid_fetch(&chunk, format!("(UID FLAGS) {modifier}")) {
                Ok(f) => f,
                Err(e) => return Err(self.err(&e)),
            };
            for f in fetches.iter() {
                let Some(uid) = f.uid else { continue };
                out.changed.insert(uid);
                if f.flags().contains(&Flag::Seen) {
                    out.seen.insert(uid);
                }
                if f.flags().contains(&Flag::Flagged) {
                    out.flagged.insert(uid);
                }
            }
            for response in self.session().take_all_unsolicited() {
                if let UnsolicitedResponse::Vanished { uids: vanished_ranges, .. } = response {
                    collect_vanished(&vanished_ranges, uids, &mut out.vanished);
                }
            }
        }
        Ok(out)
    }

    /// Keeps the selectable folders of a listing for search and the Sent `APPEND`.
    fn remember_folders(&mut self, classified: &[(FolderInfo, LabelKind)]) {
        self.sent_path = classified.iter().find(|(_, k)| *k == LabelKind::Sent).map(|(f, _)| f.path.clone());
        self.folders = classified.iter().filter(|(f, _)| f.selectable()).map(|(f, k)| (f.path.clone(), *k)).collect();
    }

    /// `(UID FLAGS)` for a set, as `(seen, flagged)`, plus every UID the server answered for.
    fn flags_for(&mut self, uids: &BTreeSet<u32>) -> Result<(BTreeSet<u32>, BTreeSet<u32>, BTreeSet<u32>), ProviderError> {
        let (mut present, mut seen, mut flagged) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for chunk in uidset::chunks(uids, FETCH_CHUNK) {
            let fetches = match self.session().uid_fetch(&chunk, "(UID FLAGS)") {
                Ok(f) => f,
                Err(e) => return Err(self.err(&e)),
            };
            for f in fetches.iter() {
                let Some(uid) = f.uid else { continue };
                present.insert(uid);
                if f.flags().contains(&Flag::Seen) {
                    seen.insert(uid);
                }
                if f.flags().contains(&Flag::Flagged) {
                    flagged.insert(uid);
                }
            }
        }
        Ok((present, seen, flagged))
    }

    /// `LIST` and `LSUB`, read from the raw lines so a name the server sends as a literal
    /// is kept as is while a quoted one is unescaped (see [`folders::decode_name`]).
    fn list_folders(&mut self) -> Result<Vec<FolderInfo>, ProviderError> {
        let (data, _) = match self.session().run("LIST \"\" \"*\"") {
            Ok(r) => r,
            Err(e) => return Err(self.err(&e)),
        };
        let (mut folders, _) = parse_list_status(&data).ok_or_else(|| ProviderError::Temporary("could not read the LIST response".into()))?;
        // Subscriptions are informational; a server without LSUB support is not an error.
        if let Ok((data, _)) = self.session().run("LSUB \"\" \"*\"") {
            if let Some((subscribed, _)) = parse_list_status(&data) {
                let set: HashSet<String> = subscribed.into_iter().map(|f| f.path).collect();
                for f in &mut folders {
                    f.subscribed = set.contains(&f.path);
                }
            }
        }
        Ok(folders)
    }

    /// The `STATUS` items to ask for.
    fn status_items(&self) -> &'static str {
        if self.caps.condstore { "MESSAGES UIDNEXT UIDVALIDITY HIGHESTMODSEQ" } else { "MESSAGES UIDNEXT UIDVALIDITY" }
    }

    /// `LIST "" "*" RETURN (SUBSCRIBED STATUS (…))`: every folder, its subscription and its
    /// state in one round trip. `None` when the server turns the command down, so the caller
    /// falls back to `LIST` + `STATUS` (and stops trying on this connection).
    fn list_with_status(&mut self) -> Result<Option<ListedWithStatus>, ProviderError> {
        let command = format!("LIST \"\" \"*\" RETURN (SUBSCRIBED STATUS ({}))", self.status_items());
        let data = match self.session().run(&command) {
            Ok((data, _)) => data,
            Err(e @ (imap::Error::Bad(_) | imap::Error::No(_))) => {
                info!("imap: LIST-STATUS refused ({e}); using LIST and STATUS");
                self.caps.list_status = false;
                return Ok(None);
            }
            Err(e) => return Err(self.err(&e)),
        };
        // A partial list would make every folder after the bad line look deleted, so a
        // response this parser can't read in full falls back to plain LIST.
        match parse_list_status(&data) {
            Some(found) => Ok(Some(found)),
            None => {
                warn!("imap: could not read the LIST-STATUS response; using LIST and STATUS");
                self.caps.list_status = false;
                Ok(None)
            }
        }
    }

    /// `STATUS` of one folder; `None` when the server has no answer for it (a `\Noselect`
    /// folder, one removed meanwhile) or it is the open folder, whose `STATUS` RFC 3501
    /// says not to rely on. The caller then opens the folder as before.
    fn status_of(&mut self, path: &str) -> Result<Option<FolderStatus>, ProviderError> {
        if self.selected.as_ref().is_some_and(|s| s.path == path) {
            return Ok(None);
        }
        // Sent by hand: the library would match the reply by the name as the server
        // escapes it, which differs from `path` for names with a quote or a backslash.
        let command = format!("STATUS {} ({})", quote_mailbox(path), self.status_items());
        match self.session().run(&command) {
            Ok((data, _)) => Ok(parse_list_status(&data).and_then(|(_, mut statuses)| statuses.remove(path))),
            Err(imap::Error::No(_)) | Err(imap::Error::Bad(_)) => Ok(None),
            Err(e) => Err(self.err(&e)),
        }
    }
}

/// Intersects `VANISHED` UID ranges directly against `known` using `BTreeSet::range` so
/// arbitrarily large server ranges (e.g. `1:4294967295`) never expand into memory.
fn collect_vanished(ranges: &[std::ops::RangeInclusive<u32>], known: &BTreeSet<u32>, out: &mut BTreeSet<u32>) {
    for range in ranges {
        if range.start() <= range.end() {
            out.extend(known.range(range.clone()).copied());
        }
    }
}

/// The folders and `STATUS` lines of a `LIST`, `LSUB` or `LIST … RETURN (SUBSCRIBED
/// STATUS …)` response. `None` when any line can't be parsed: the list would be incomplete.
fn parse_list_status(data: &[u8]) -> Option<ListedWithStatus> {
    let (mut folders, mut statuses) = (Vec::new(), HashMap::new());
    let mut rest = data;
    while !rest.is_empty() {
        let Ok((next, response)) = imap_proto::parser::parse_response(rest) else {
            let line = rest.split(|b| *b == b'\n').next().unwrap_or_default();
            debug!("imap: unparsed LIST-STATUS line: {}", String::from_utf8_lossy(line));
            return None;
        };
        let line = &rest[..rest.len() - next.len()];
        match response {
            Response::MailboxData(MailboxDatum::List { name_attributes, delimiter, name }) => {
                let attributes: Vec<String> = name_attributes.iter().map(folders::attribute_name).collect();
                let subscribed = attributes.iter().any(|a| a.eq_ignore_ascii_case("\\Subscribed"));
                folders.push(FolderInfo { path: folders::decode_name(line, &name), delimiter: delimiter.map(|d| d.into_owned()), attributes, subscribed });
            }
            Response::MailboxData(MailboxDatum::Status { mailbox, status }) => {
                let mut s = FolderStatus::default();
                for item in status {
                    match item {
                        StatusAttribute::UidValidity(v) => s.uidvalidity = v,
                        StatusAttribute::UidNext(v) => s.uid_next = v,
                        StatusAttribute::Messages(v) => s.exists = v,
                        StatusAttribute::HighestModSeq(v) => s.highest_modseq = Some(v),
                        _ => {}
                    }
                }
                statuses.insert(folders::decode_name(line, &mailbox), s);
            }
            _ => {}
        }
        rest = next;
    }
    Some((folders, statuses))
}

/// What a `CHANGEDSINCE` fetch reported.
#[derive(Debug, Default)]
struct ChangedSince {
    /// UIDs of the set whose MODSEQ is above the cursor (their flags may have changed).
    changed: BTreeSet<u32>,
    seen: BTreeSet<u32>,
    flagged: BTreeSet<u32>,
    /// UIDs of the set the server reported `VANISHED` (QRESYNC only).
    vanished: BTreeSet<u32>,
}

/// How far the last send attempt of a draft got in this process, for `reconcile_send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendPhase {
    /// SMTP failed before `DATA` was accepted: nothing left this machine.
    BeforeData,
    /// The body was written and the connection dropped: the server may have queued it.
    AfterData,
    /// SMTP accepted the message.
    Accepted,
}

pub struct ImapProvider {
    servers: MailServers,
    /// The password, or the OAuth session's token source.
    credential: Credential,
    /// SMTP password when it differs from the incoming one.
    outgoing_password: Option<String>,
    inbox_limit: usize,
    timeout: Duration,
    conn: Mutex<Conn>,
    send_phases: Mutex<HashMap<String, SendPhase>>,
    /// See [`ImapProvider::server_files_sent`].
    server_files_sent: bool,
    /// See [`SERVER_COPY_WAIT`]; shorter in tests.
    server_copy_wait: Duration,
}

impl std::fmt::Debug for ImapProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The password is deliberately absent.
        f.debug_struct("ImapProvider").field("incoming", &self.servers.incoming).field("inbox_limit", &self.inbox_limit).finish()
    }
}

impl ImapProvider {
    /// `credential` is the account's password, or its OAuth token source.
    pub fn new(servers: MailServers, credential: impl Into<Credential>) -> Self {
        // Microsoft files what its SMTP server accepts in the Sent folder this account reads,
        // a moment after accepting it, but only when it serves both sides: as a relay for
        // another provider's mailbox it files nothing there.
        let server_files_sent = crate::microsoft::is_microsoft_host(&servers.incoming.host) && crate::microsoft::is_microsoft_host(&servers.outgoing.host);
        Self {
            server_files_sent,
            servers,
            credential: credential.into(),
            outgoing_password: None,
            inbox_limit: 100,
            timeout: DEFAULT_TIMEOUT,
            conn: Mutex::new(Conn { session: None, selected: None, desynced: false, caps: Capabilities::default(), relist_pending: false, renamed: Vec::new(), sent_path: None, drafts_path: None, folders: Vec::new(), unopenable: HashSet::new() }),
            send_phases: Mutex::new(HashMap::new()),
            server_copy_wait: SERVER_COPY_WAIT,
        }
    }

    /// How long a send waits for the server's own Sent copy (see [`Self::server_files_sent`]).
    pub fn with_server_copy_wait(mut self, wait: Duration) -> Self {
        self.server_copy_wait = wait;
        self
    }

    /// Whether the SMTP server files what it accepts in the Sent folder this account reads, as
    /// Outlook.com and Microsoft 365 do: appending a copy of our own there would leave two.
    pub fn server_files_sent(&self) -> bool {
        self.server_files_sent
    }

    /// Overrides [`Self::server_files_sent`], which follows the server host names.
    pub fn with_server_files_sent(mut self, files: bool) -> Self {
        self.server_files_sent = files;
        self
    }

    /// The SMTP password, when "use the same password" was not chosen at setup.
    pub fn with_outgoing_password(mut self, password: Option<String>) -> Self {
        self.outgoing_password = password.filter(|p| !p.is_empty());
        self
    }

    /// What SMTP signs in with: the separate outgoing password, or the incoming credential.
    fn outgoing_credential(&self) -> Credential {
        match &self.outgoing_password {
            Some(password) => Credential::Password(password.clone()),
            None => self.credential.clone(),
        }
    }

    /// Newest Inbox messages to list on first download; other folders scale with it, with
    /// the same split the Gmail provider uses.
    pub fn with_inbox_limit(mut self, inbox_limit: usize) -> Self {
        self.inbox_limit = inbox_limit.max(20);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn servers(&self) -> &MailServers {
        &self.servers
    }

    /// Signs in with each of `names` as the incoming user name in turn and returns the first
    /// the server accepts, for services whose user name may be the address's name part or
    /// the whole address (see [`crate::app_passwords`]). Every name refused is
    /// [`ProviderError::SignInRequired`]; any other failure stops at once.
    pub fn probe_user_names(servers: &MailServers, credential: &Credential, names: &[String], timeout: Duration) -> Result<String, ProviderError> {
        for name in names {
            let endpoint = ServerEndpoint { username: name.clone(), ..servers.incoming.clone() };
            match connection::connect(&endpoint, credential, timeout) {
                Ok(mut session) => {
                    let _ = session.logout();
                    return Ok(name.clone());
                }
                Err(ProviderError::SignInRequired) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(ProviderError::SignInRequired)
    }

    /// Starts the account's `IDLE` thread on its own connection (see [`idle`]). The
    /// callback runs on that thread; the app turns it into a sync request.
    pub fn idle_watcher(&self, on_event: impl Fn(idle::IdleEvent) + Send + 'static) -> idle::IdleWatcher {
        idle::watch(self.servers.incoming.clone(), self.credential.clone(), self.timeout, on_event)
    }

    /// Server extensions seen at login, once connected.
    pub fn capabilities(&self) -> Capabilities {
        self.conn.lock().map(|c| c.caps).unwrap_or_default()
    }

    fn folder_limit(&self, kind: LabelKind) -> usize {
        let scale = self.inbox_limit as f32 / 100.;
        let base: usize = match kind {
            LabelKind::Inbox => return self.inbox_limit,
            LabelKind::Sent | LabelKind::Archive => 40,
            LabelKind::Trash | LabelKind::User => 20,
            LabelKind::Spam => 10,
            _ => 20,
        };
        ((base as f32) * scale).round().max(10.) as usize
    }

    fn ensure_connected(&self, conn: &mut Conn) -> Result<(), ProviderError> {
        if conn.session.is_some() {
            return Ok(());
        }
        let mut session = connection::connect(&self.servers.incoming, &self.credential, self.timeout)?;
        let caps = session.capabilities().map_err(|e| map_error(&e))?;
        let has_literal_plus = caps.has_str("LITERAL+");
        let has_literal_minus = caps.has_str("LITERAL-");
        let mut capabilities = Capabilities {
            special_use: caps.has_str("SPECIAL-USE"),
            move_: caps.has_str("MOVE"),
            uidplus: caps.has_str("UIDPLUS"),
            condstore: caps.has_str("CONDSTORE"),
            qresync: false,
            idle: caps.has_str("IDLE"),
            literal_plus: has_literal_plus || has_literal_minus,
            literal_minus_only: !has_literal_plus && has_literal_minus,
            list_status: caps.has_str("LIST-STATUS"),
        };
        // QRESYNC must be enabled per connection (RFC 7162); a server that answers without
        // `* ENABLED QRESYNC` gets the CONDSTORE path, or the plain one.
        if caps.has_str("ENABLE") && caps.has_str("QRESYNC") {
            match session.run("ENABLE QRESYNC") {
                Ok((lines, _)) => {
                    let text = String::from_utf8_lossy(&lines).to_ascii_uppercase();
                    capabilities.qresync = text.contains("ENABLED") && text.contains("QRESYNC");
                    capabilities.condstore |= capabilities.qresync;
                }
                Err(e) => debug!("imap: ENABLE QRESYNC failed ({e}); using CONDSTORE or polling"),
            }
        }
        conn.caps = capabilities;
        conn.session = Some(session);
        conn.selected = None;
        conn.desynced = false;
        Ok(())
    }

    /// Whether the next change cycle should re-list folders (a write created one).
    pub fn relist_pending(&self) -> bool {
        self.conn.lock().map(|c| c.relist_pending).unwrap_or(false)
    }

    /// Runs `f` on the account's connection, opening it when needed. A connection that was
    /// reused and turns out dead is reopened once; the closure must therefore be safe to run
    /// twice (build results locally, return them).
    fn with_session<T>(&self, f: impl FnMut(&mut Conn) -> Result<T, ProviderError>) -> Result<T, ProviderError> {
        self.with_session_inner(true, f)
    }

    /// Like [`Self::with_session`], but never automatically retries a reused session on
    /// `Offline` (used for non-idempotent folder mutations).
    fn with_session_once<T>(&self, f: impl FnMut(&mut Conn) -> Result<T, ProviderError>) -> Result<T, ProviderError> {
        self.with_session_inner(false, f)
    }

    fn with_session_inner<T>(&self, retry: bool, mut f: impl FnMut(&mut Conn) -> Result<T, ProviderError>) -> Result<T, ProviderError> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let reused = guard.session.is_some();
        self.ensure_connected(&mut guard)?;
        let drop_session = |g: &mut Conn| {
            g.session = None;
            g.selected = None;
            g.desynced = false;
        };
        let needs_drop = |g: &Conn, result: &Result<T, ProviderError>| {
            g.desynced
                || matches!(result, Err(ProviderError::Offline))
                || matches!(result, Err(ProviderError::Temporary(msg)) if msg.starts_with("the server's reply could not be read:"))
        };
        guard.desynced = false;
        let result = f(&mut guard);
        match result {
            Err(ProviderError::Offline) if reused && retry => {
                drop_session(&mut guard);
                self.ensure_connected(&mut guard)?;
                guard.desynced = false;
                let result = f(&mut guard);
                if needs_drop(&guard, &result) {
                    drop_session(&mut guard);
                }
                result
            }
            other => {
                if needs_drop(&guard, &other) {
                    drop_session(&mut guard);
                }
                other
            }
        }
    }

    /// Closes the connection politely. The next call reconnects.
    pub fn disconnect(&self) {
        if let Ok(mut guard) = self.conn.lock() {
            if let Some(mut s) = guard.session.take() {
                let _ = s.logout();
            }
            guard.selected = None;
        }
    }

    fn local_id(account: &Account) -> MessageId {
        MessageId(format!("{}:{}", account.id.0, MessageId::generate().0))
    }

    fn flags_of(fetch: &imap::types::Fetch<'_>, label: &LabelId, provider_id: ProviderId) -> MessageFlags {
        MessageFlags {
            provider_id: Some(provider_id),
            label_ids: [label.clone()].into_iter().collect(),
            is_read: fetch.flags().contains(&Flag::Seen),
            is_starred: fetch.flags().contains(&Flag::Flagged),
            received_at: fetch.internal_date().map(|d| d.timestamp_millis()),
        }
    }

    /// Header-only rows for `uids` in the examined folder (`BODY.PEEK[HEADER]`), newest
    /// first. Also reports each UID's flags.
    fn fetch_headers(conn: &mut Conn, account: &Account, path: &str, uidvalidity: u32, uids: &BTreeSet<u32>) -> Result<(Vec<Message>, BTreeSet<u32>, BTreeSet<u32>), ProviderError> {
        let label = folders::label_id(&account.id, path);
        let mut rows = Vec::new();
        let (mut seen, mut flagged) = (BTreeSet::new(), BTreeSet::new());
        for chunk in uidset::chunks(uids, FETCH_CHUNK / 4) {
            let fetches = match conn.session().uid_fetch(&chunk, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])") {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            for f in fetches.iter() {
                if f.flags().contains(&Flag::Draft) { continue; }
                let Some(uid) = f.uid else { continue };
                if f.flags().contains(&Flag::Seen) {
                    seen.insert(uid);
                }
                if f.flags().contains(&Flag::Flagged) {
                    flagged.insert(uid);
                }
                let pid = MessageRef::provider_id(path, uidvalidity, uid);
                let flags = Self::flags_of(f, &label, pid);
                rows.push(headers_from_rfc822(account, f.header().unwrap_or_default(), Self::local_id(account), &flags));
            }
        }
        rows.sort_by(|a, b| b.date.cmp(&a.date));
        Ok((rows, seen, flagged))
    }

    /// Full messages for `uids` in the examined folder. Large messages take the
    /// `BODYSTRUCTURE` path. UIDs the server no longer has are skipped.
    ///
    /// One large message whose fetch fails is stored from its headers and the
    /// batch continues. A quoted filename with a byte above 0x7F (Proton Bridge
    /// sends UTF-8; imap-proto's `quoted()` accepts only 0x01–0x7F) makes that
    /// FETCH fail or drops the connection. Failing the batch would mark the
    /// account offline and stop every other download. The account is offline
    /// only when the server itself cannot be reached again.
    fn fetch_bodies(&self, conn: &mut Conn, account: &Account, path: &str, uidvalidity: u32, uids: &BTreeSet<u32>) -> Result<Vec<Message>, ProviderError> {
        let label = folders::label_id(&account.id, path);
        let mut out = Vec::new();
        let mut sizes: HashMap<u32, u32> = HashMap::new();
        for chunk in uidset::chunks(uids, FETCH_CHUNK) {
            let fetches = match conn.session().uid_fetch(&chunk, "(UID FLAGS RFC822.SIZE)") {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            for f in fetches.iter() {
                if f.flags().contains(&Flag::Draft) { continue; }
                if let Some(uid) = f.uid {
                    sizes.insert(uid, f.size.unwrap_or(0));
                }
            }
        }
        let small: BTreeSet<u32> = sizes.iter().filter(|(_, s)| **s < structure::LARGE_MESSAGE_BYTES).map(|(u, _)| *u).collect();
        // Lowest UID first, so a message after one that cannot be read is still fetched.
        let mut large: Vec<u32> = sizes.iter().filter(|(_, s)| **s >= structure::LARGE_MESSAGE_BYTES).map(|(u, _)| *u).collect();
        large.sort_unstable();
        for chunk in uidset::chunks(&small, 20) {
            let fetches = match conn.session().uid_fetch(&chunk, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])") {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            for f in fetches.iter() {
                let (Some(uid), Some(body)) = (f.uid, f.body()) else { continue };
                if f.flags().contains(&Flag::Draft) { continue; }
                let flags = Self::flags_of(f, &label, MessageRef::provider_id(path, uidvalidity, uid));
                out.push(message_from_rfc822(account, body, Self::local_id(account), &flags));
            }
        }
        for uid in large {
            match Self::fetch_large(conn, account, path, uidvalidity, uid, &label) {
                Ok(Some(m)) => out.push(m),
                Ok(None) => {}
                Err(err) if matches!(err, ProviderError::Offline | ProviderError::Temporary(_) | ProviderError::Rejected(_)) => {
                    warn!("imap: {path} uid {uid} could not be read ({err}); keeping its headers");
                    // The failed FETCH can leave unread bytes. Drop the socket.
                    // LOGOUT would wait out the read timeout on a desynced stream.
                    conn.session = None;
                    conn.selected = None;
                    self.ensure_connected(conn)?;
                    if !conn.examine_for(path, uidvalidity)? {
                        // The folder changed while reconnecting. The rest of this
                        // batch is the old UIDVALIDITY; the next sync re-queues it.
                        break;
                    }
                    match Self::fetch_header_only(conn, account, path, uidvalidity, uid, &label) {
                        Ok(Some(m)) => out.push(m),
                        Ok(None) => {}
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn fetch_large(conn: &mut Conn, account: &Account, path: &str, uidvalidity: u32, uid: u32, label: &LabelId) -> Result<Option<Message>, ProviderError> {
        let fetches = match conn.session().uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])") {
            Ok(f) => f,
            Err(e) => return Err(conn.err(&e)),
        };
        let Some(f) = fetches.iter().find(|f| f.uid == Some(uid)) else { return Ok(None) };
        if f.flags().contains(&Flag::Draft) { return Ok(None); }
        let header = f.header().unwrap_or_default().to_vec();
        let flags = Self::flags_of(f, label, MessageRef::provider_id(path, uidvalidity, uid));
        let Some(bs) = f.bodystructure() else {
            warn!("imap: {path} uid {uid} is large and has no BODYSTRUCTURE; storing headers only");
            return Ok(Some(headers_from_rfc822(account, &header, Self::local_id(account), &flags)));
        };
        let plan = structure::plan(bs);
        let sections = plan.text_sections();
        let mut parts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        if !sections.is_empty() {
            let query = if plan.single_part {
                format!("(UID BODY.PEEK[TEXT]<0.{}>)", structure::TEXT_PART_LIMIT)
            } else {
                let items: Vec<String> = sections.iter().map(|s| format!("BODY.PEEK[{s}]<0.{}> BODY.PEEK[{s}.MIME]", structure::TEXT_PART_LIMIT)).collect();
                format!("(UID {})", items.join(" "))
            };
            let fetched = match conn.session().uid_fetch(uid.to_string(), query) {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            if let Some(f) = fetched.iter().find(|f| f.uid == Some(uid)) {
                if plan.single_part {
                    parts.push((Vec::new(), f.text().unwrap_or_default().to_vec()));
                } else {
                    for s in &sections {
                        let section_path: Vec<u32> = s.split('.').filter_map(|n| n.parse().ok()).collect();
                        let body = f.section(&SectionPath::Part(section_path.clone(), None)).unwrap_or_default().to_vec();
                        let mime = f.section(&SectionPath::Part(section_path, Some(MessageSection::Mime))).unwrap_or_default().to_vec();
                        parts.push((mime, body));
                    }
                }
            }
        }
        let bytes = structure::synthetic_message(&header, &parts, plan.single_part);
        let local_id = Self::local_id(account);
        let mut message = message_from_rfc822(account, &bytes, local_id.clone(), &flags);
        message.attachments = plan
            .attachments
            .iter()
            .enumerate()
            .map(|(n, a)| Attachment {
                id: AttachmentId(format!("{}:att-{n}", local_id.0)),
                message_id: local_id.clone(),
                filename: a.filename.clone().unwrap_or_else(|| format!("attachment-{}", n + 1)),
                mime_type: a.mime.clone(),
                size_bytes: a.size,
                local_path: None,
                provider_id: Some(ProviderId(a.section.clone())),
                content_id: a.content_id.clone(),
            })
            .collect();
        Ok(Some(message))
    }

    /// Headers for one large message whose `BODYSTRUCTURE` fetch failed. The
    /// structure is left out: that is the response that could not be read.
    fn fetch_header_only(conn: &mut Conn, account: &Account, path: &str, uidvalidity: u32, uid: u32, label: &LabelId) -> Result<Option<Message>, ProviderError> {
        let fetches = match conn.session().uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE BODY.PEEK[HEADER])") {
            Ok(f) => f,
            Err(e) => return Err(conn.err(&e)),
        };
        let Some(f) = fetches.iter().find(|f| f.uid == Some(uid)) else { return Ok(None) };
        if f.flags().contains(&Flag::Draft) { return Ok(None); }
        let flags = Self::flags_of(f, label, MessageRef::provider_id(path, uidvalidity, uid));
        Ok(Some(headers_from_rfc822(account, f.header().unwrap_or_default(), Self::local_id(account), &flags)))
    }

    /// Lists folders, builds labels and resets `cp.folders` to match (keeping cursors of
    /// folders that are still there). Returns the labels and the provider ids of messages in
    /// folders that disappeared.
    fn relist(&self, conn: &mut Conn, account: &Account, cp: &mut Checkpoint) -> Result<(Vec<Label>, Vec<ProviderId>), ProviderError> {
        let listed = conn.list_folders()?;
        Ok(self.relist_from(conn, account, cp, &listed))
    }

    /// [`Self::relist`] from a listing already read. A user folder the server refused to
    /// open is shown as folder-only; a system folder (Inbox, Sent, Trash, …) keeps its
    /// kind, since losing it would reject deletes and sent copies over one refused
    /// `EXAMINE`, and is simply tried again.
    fn relist_from(&self, conn: &mut Conn, account: &Account, cp: &mut Checkpoint, listed: &[FolderInfo]) -> (Vec<Label>, Vec<ProviderId>) {
        let mut classified = folders::classify(listed, self.servers.imap.as_ref());
        for (info, kind) in &mut classified {
            if *kind == LabelKind::User && conn.unopenable.contains(&info.path) {
                *kind = LabelKind::Container;
            }
        }
        let labels = folders::labels_for(&account.id, &classified);
        let mut deleted = Vec::new();
        for (old, new) in std::mem::take(&mut conn.renamed) {
            if let Some(cursor) = cp.folders.remove(&old) {
                cp.folders.insert(new, cursor);
            }
        }
        let mut next: BTreeMap<String, FolderCursor> = BTreeMap::new();
        for (info, kind) in &classified {
            if *kind == LabelKind::Container {
                continue;
            }
            let mut cursor = cp.folders.remove(&info.path).unwrap_or_else(|| FolderCursor { fresh: true, ..Default::default() });
            cursor.kind = kind.as_key().to_owned();
            cursor.delimiter = info.delimiter.clone();
            cursor.special_use = info.special_use();
            cursor.subscribed = info.subscribed;
            next.insert(info.path.clone(), cursor);
        }
        for (path, gone) in std::mem::take(&mut cp.folders) {
            deleted.extend(gone.known_set().into_iter().map(|uid| MessageRef::provider_id(&path, gone.uidvalidity, uid)));
        }
        cp.folders = next;
        cp.listed_at = now();
        conn.drafts_path = folders::drafts_folder(listed).map(|f| f.path.clone());
        conn.remember_folders(&classified);
        conn.relist_pending = false;
        (labels, deleted)
    }

    /// What changes the label list: paths, kinds, nesting and subscriptions.
    fn folder_shape(cp: &Checkpoint) -> FolderShape {
        cp.folders.iter().map(|(p, c)| (p.clone(), c.kind.clone(), c.delimiter.clone(), c.special_use.clone(), c.subscribed)).collect()
    }

    /// The folder list, plus each folder's state when the server gives it with the list.
    fn list_and_status(conn: &mut Conn) -> Result<ListedWithStatus, ProviderError> {
        if conn.caps.list_status {
            if let Some(found) = conn.list_with_status()? {
                return Ok(found);
            }
        }
        Ok((conn.list_folders()?, HashMap::new()))
    }

    /// Selects the newest N of a folder as its cursor and returns their provider ids,
    /// newest first.
    fn reset_folder(&self, conn: &mut Conn, path: &str, cursor: &mut FolderCursor, uidvalidity: u32, modseq: u64, server: &BTreeSet<u32>) -> Result<Vec<ProviderId>, ProviderError> {
        let limit = self.folder_limit(cursor.label_kind());
        let keep: BTreeSet<u32> = server.iter().rev().take(limit).copied().collect();
        let (_, seen, flagged) = if keep.is_empty() { Default::default() } else { conn.flags_for(&keep)? };
        cursor.uidvalidity = uidvalidity;
        cursor.highest_uid = server.iter().next_back().copied().unwrap_or(0);
        cursor.highest_modseq = if conn.caps.condstore { modseq } else { 0 };
        cursor.set_flags(&keep, &seen, &flagged);
        cursor.fresh = false;
        Ok(keep.iter().rev().map(|uid| MessageRef::provider_id(path, uidvalidity, *uid)).collect())
    }

    fn snapshot(&self, account: &Account) -> Result<MailboxSnapshot, ProviderError> {
        self.with_session(|conn| {
            let mut cp = Checkpoint { version: Checkpoint::VERSION, ..Default::default() };
            conn.unopenable.clear();
            let (mut labels, _) = self.relist(conn, account, &mut cp)?;
            let mut ids: Vec<ProviderId> = Vec::new();
            // Inbox first so the first bodies downloaded are the ones shown first.
            let mut order: Vec<String> = cp.folders.keys().cloned().collect();
            order.sort_by_key(|p| labels.iter().position(|l| l.provider_id.as_ref().map(|x| x.0.as_str()) == Some(p.as_str())).unwrap_or(usize::MAX));
            for path in order {
                let Some(cursor) = cp.folders.get_mut(&path) else { continue };
                let mailbox = match conn.examine(&path) {
                    Ok(m) => m,
                    Err(ProviderError::Rejected(reason)) => {
                        warn!("imap: folder {path} cannot be opened ({reason}); shown as folder-only");
                        conn.unopenable.insert(path.clone());
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let uidvalidity = mailbox.uid_validity.unwrap_or(0);
                let server = if mailbox.exists == 0 { BTreeSet::new() } else { conn.uid_search_all()? };
                ids.extend(self.reset_folder(conn, &path, cursor, uidvalidity, mailbox.highest_mod_seq.unwrap_or(0), &server)?);
                cursor.uid_next = mailbox.uid_next.unwrap_or(0);
                cursor.exists = mailbox.exists;
            }
            if !conn.unopenable.is_empty() {
                // Listed again so the refused folders become containers without cursors.
                labels = self.relist(conn, account, &mut cp)?.0;
            }
            info!("imap: {} folders, {} recent messages queued for download", cp.folders.len(), ids.len());
            Ok(MailboxSnapshot { labels, messages: Vec::new(), message_ids: ids, checkpoint: Some(cp.to_json()) })
        })
    }

    /// One change cycle. `verify` checks instead of trusting shortcuts: every folder is
    /// opened (no `STATUS` skip), deletions come from the full UID list and flags from a full
    /// fetch (no `CHANGEDSINCE`), the label list is always reported, and `complete` lists
    /// every message held so the engine can repair the store.
    fn changes(&self, account: &Account, checkpoint: &str, verify: bool) -> Result<RemoteChanges, ProviderError> {
        let base = Checkpoint::parse(checkpoint)?;
        self.with_session(|conn| {
            let mut cp = base.clone();
            cp.cycle += 1;
            let mut changes = RemoteChanges::default();
            if verify {
                // A folder that could not be opened before gets another try.
                conn.unopenable.clear();
            }
            // With LIST-STATUS the folder list comes every cycle: the same command says which
            // folders changed, and a folder made, renamed or removed elsewhere shows at the
            // next sync. Without it the list is read hourly (or when forced) and each folder
            // gets a `STATUS` below before it is opened.
            let force = verify || cp.folders.is_empty() || conn.relist_pending;
            let statuses = if force || conn.caps.list_status || now() - cp.listed_at > LIST_INTERVAL_MS {
                let before = Self::folder_shape(&cp);
                let (listed, statuses) = Self::list_and_status(conn)?;
                let (labels, deleted) = self.relist_from(conn, account, &mut cp, &listed);
                if force || Self::folder_shape(&cp) != before {
                    changes.labels = Some(labels);
                }
                changes.deleted_provider_ids.extend(deleted);
                statuses
            } else {
                HashMap::new()
            };
            // Verifying: what each folder holds beyond the tracked window, by provider id.
            let mut untracked: Vec<ProviderId> = Vec::new();
            let mut skipped = 0usize;
            let mut vanished: Vec<String> = Vec::new();
            let mut relist_needed = false;
            let paths: Vec<String> = cp.folders.keys().cloned().collect();
            for path in paths {
                let (is_inbox, fresh) = cp.folders.get(&path).map_or((false, true), |c| (c.label_kind() == LabelKind::Inbox, c.fresh));
                let flags_due = is_inbox || cp.cycle % FLAG_REFRESH_EVERY == 0;
                // Unchanged since the last read: don't open it. The open folder's `STATUS`
                // is not relied on (RFC 3501), so it is always read.
                let status = if verify || conn.selected.as_ref().is_some_and(|s| s.path == path) || fresh {
                    None
                } else if let Some(s) = statuses.get(&path) {
                    Some(*s)
                } else if !conn.caps.list_status {
                    conn.status_of(&path)?
                } else {
                    None
                };
                let cursor = cp.folders.get_mut(&path).expect("present");
                if status.is_some_and(|s| folder_unchanged(cursor, &s, conn.caps.condstore, flags_due)) {
                    skipped += 1;
                    continue;
                }
                let mailbox = match conn.examine(&path) {
                    Ok(m) => m,
                    // A failed read of a previously synchronized folder is not evidence
                    // that its mail was deleted. Keep the old checkpoint and cache so a
                    // later cycle can retry, even for a server's generic NO response.
                    Err(e @ ProviderError::Rejected(_)) if !cursor.fresh => {
                        if conn.list_folders()?.iter().any(|f| f.path == path) {
                            return Err(e);
                        }
                        // A fresh LIST confirms that the folder really disappeared.
                        changes.deleted_provider_ids.extend(cursor.known_set().into_iter().map(|uid| MessageRef::provider_id(&path, cursor.uidvalidity, uid)));
                        vanished.push(path.clone());
                        relist_needed = true;
                        continue;
                    }
                    Err(ProviderError::Rejected(reason)) => {
                        info!("imap: new folder {path} cannot be opened ({reason}); shown as folder-only");
                        // Still listed next time, it is treated as folder-only rather than
                        // dropped and re-added for ever.
                        conn.unopenable.insert(path.clone());
                        vanished.push(path.clone());
                        relist_needed = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let uidvalidity = mailbox.uid_validity.unwrap_or(0);
                let server_modseq = mailbox.highest_mod_seq.unwrap_or(0);
                if cursor.fresh || cursor.uidvalidity != uidvalidity {
                    if !cursor.fresh {
                        info!("imap: UIDVALIDITY of {path} changed; re-listing the folder");
                        changes.deleted_provider_ids.extend(cursor.known_set().into_iter().map(|uid| MessageRef::provider_id(&path, cursor.uidvalidity, uid)));
                    }
                    let server = if mailbox.exists == 0 { BTreeSet::new() } else { conn.uid_search_all()? };
                    changes.message_ids.extend(self.reset_folder(conn, &path, cursor, uidvalidity, server_modseq, &server)?);
                    if verify {
                        let kept = cursor.known_set();
                        untracked.extend(server.difference(&kept).map(|uid| MessageRef::provider_id(&path, uidvalidity, *uid)));
                    }
                    cursor.uid_next = mailbox.uid_next.unwrap_or(0);
                    cursor.exists = mailbox.exists;
                    continue;
                }
                let mut known = cursor.known_set();
                let (mut seen, mut flagged) = (uidset::decode(&cursor.seen), uidset::decode(&cursor.flagged));
                let limit = self.folder_limit(cursor.label_kind()).max(200);
                // The fast path needs CONDSTORE on both sides of the cursor; QRESYNC (enabled
                // on this connection) additionally makes VANISHED report deletions.
                let fast = !verify && conn.caps.condstore && cursor.highest_modseq > 0 && server_modseq > 0;
                let qresync = fast && conn.caps.qresync;
                // Without QRESYNC the whole UID list is the only way to see deletions.
                let server_all: Option<BTreeSet<u32>> = if qresync {
                    None
                } else if mailbox.exists == 0 {
                    Some(BTreeSet::new())
                } else {
                    Some(conn.uid_search_all()?)
                };
                let since = if fast && server_modseq != cursor.highest_modseq && !known.is_empty() { conn.changed_since(&known, cursor.highest_modseq, qresync)? } else { ChangedSince::default() };
                // Deletions: known locally, gone from the server.
                let gone: BTreeSet<u32> = match &server_all {
                    Some(all) => known.difference(all).copied().collect(),
                    None => since.vanished.intersection(&known).copied().collect(),
                };
                changes.deleted_provider_ids.extend(gone.iter().map(|uid| MessageRef::provider_id(&path, uidvalidity, *uid)));
                known.retain(|u| !gone.contains(u));
                // New mail: above the highest UID seen, oldest-first bounded per cycle so
                // bursts > limit never skip intermediate UIDs.
                let all_new: BTreeSet<u32> = match &server_all {
                    Some(all) => all.iter().filter(|u| **u > cursor.highest_uid).copied().collect(),
                    None if mailbox.uid_next.is_some_and(|next| next <= cursor.highest_uid.saturating_add(1)) => BTreeSet::new(),
                    None => conn.uids_above(cursor.highest_uid)?,
                };
                let more_new = all_new.len() > limit;
                let new: BTreeSet<u32> = all_new.into_iter().take(limit).collect();
                if !new.is_empty() {
                    let (rows, new_seen, new_flagged) = Self::fetch_headers(conn, account, &path, uidvalidity, &new)?;
                    changes.message_ids.extend(rows.iter().filter_map(|m| m.provider_id.clone()));
                    changes.upserts.extend(rows);
                    known.extend(new.iter().copied());
                    seen.extend(new_seen);
                    flagged.extend(new_flagged);
                }
                let old: BTreeSet<u32> = known.difference(&new).copied().collect();
                let folder_label = folders::label_id(&account.id, &path);
                let is_sent = cursor.label_kind() == LabelKind::Sent;
                let emit_relabels = |relabels: &mut Vec<crate::Relabel>, uids: &BTreeSet<u32>, seen_set: &BTreeSet<u32>, flagged_set: &BTreeSet<u32>| {
                    for &uid in uids {
                        relabels.push(crate::Relabel {
                            provider_id: MessageRef::provider_id(&path, uidvalidity, uid),
                            state: Some(crate::LabelState {
                                label_ids: [folder_label.clone()].into_iter().collect(),
                                is_read: seen_set.contains(&uid),
                                is_starred: flagged_set.contains(&uid),
                                is_important: false,
                                category: None,
                                is_sent,
                            }),
                        });
                    }
                };
                if fast {
                    // Flag changes: emit relabel updates directly without re-downloading headers.
                    let touched: BTreeSet<u32> = since.changed.intersection(&old).copied().collect();
                    let flipped: BTreeSet<u32> = touched.iter().filter(|u| seen.contains(u) != since.seen.contains(u) || flagged.contains(u) != since.flagged.contains(u)).copied().collect();
                    if !flipped.is_empty() {
                        emit_relabels(&mut changes.relabeled, &flipped, &since.seen, &since.flagged);
                    }
                    for uid in &touched {
                        if since.seen.contains(uid) {
                            seen.insert(*uid);
                        } else {
                            seen.remove(uid);
                        }
                        if since.flagged.contains(uid) {
                            flagged.insert(*uid);
                        } else {
                            flagged.remove(uid);
                        }
                    }
                } else {
                    // Flag changes: the Inbox every cycle, other folders now and then.
                    let refresh = verify || cursor.label_kind() == LabelKind::Inbox || cp.cycle % FLAG_REFRESH_EVERY == 0;
                    if refresh && !old.is_empty() {
                        let (_, now_seen, now_flagged) = conn.flags_for(&old)?;
                        let changed: BTreeSet<u32> = old.iter().filter(|u| seen.contains(u) != now_seen.contains(u) || flagged.contains(u) != now_flagged.contains(u)).copied().collect();
                        if !changed.is_empty() {
                            emit_relabels(&mut changes.relabeled, &changed, &now_seen, &now_flagged);
                        }
                        seen = seen.difference(&old).copied().chain(now_seen).collect();
                        flagged = flagged.difference(&old).copied().chain(now_flagged).collect();
                    }
                }
                if more_new {
                    let fetched_top = new.iter().next_back().copied().unwrap_or(cursor.highest_uid);
                    cursor.highest_uid = cursor.highest_uid.max(fetched_top);
                } else {
                    let top = match &server_all {
                        Some(all) => all.iter().next_back().copied(),
                        None => mailbox.uid_next.map(|n| n.saturating_sub(1)).or_else(|| new.iter().next_back().copied()),
                    };
                    cursor.highest_uid = cursor.highest_uid.max(top.unwrap_or(0));
                }
                cursor.highest_modseq = if conn.caps.condstore { server_modseq } else { 0 };
                if verify {
                    if let Some(all) = &server_all {
                        untracked.extend(all.difference(&known).map(|uid| MessageRef::provider_id(&path, uidvalidity, *uid)));
                    }
                }
                cursor.set_flags(&known, &seen, &flagged);
                // Keep uid_next = 0 while more_new remains so folder_unchanged() never skips the catch-up cycle.
                cursor.uid_next = if more_new { 0 } else { mailbox.uid_next.unwrap_or(0) };
                cursor.exists = mailbox.exists;
            }
            debug!("imap: {} of {} folders unchanged, not opened", skipped, cp.folders.len());
            for path in vanished {
                cp.folders.remove(&path);
            }
            if relist_needed {
                let (labels, deleted) = self.relist(conn, account, &mut cp)?;
                changes.labels = Some(labels);
                changes.deleted_provider_ids.extend(deleted);
            }
            if verify {
                let mut complete = Vec::new();
                for (path, c) in &cp.folders {
                    let (seen, flagged) = (uidset::decode(&c.seen), uidset::decode(&c.flagged));
                    complete.extend(c.known_set().into_iter().map(|uid| RemoteState { provider_id: MessageRef::provider_id(path, c.uidvalidity, uid), read: seen.contains(&uid), starred: flagged.contains(&uid) }));
                }
                info!("imap: verified {} folders, {} messages tracked, {} more held", cp.folders.len(), complete.len(), untracked.len());
                changes.complete = Some(complete);
                changes.untracked = untracked;
            }
            changes.checkpoint = Some(cp.to_json());
            Ok(changes)
        })
    }

    fn messages(&self, account: &Account, ids: &[ProviderId]) -> Result<Vec<Message>, ProviderError> {
        // Group by folder and UIDVALIDITY, keeping the first-seen order of folders.
        let mut groups: Vec<((String, u32), BTreeSet<u32>)> = Vec::new();
        for id in ids {
            let Some(r) = MessageRef::parse(id) else {
                warn!("imap: ignoring malformed provider id {:?}", id.0);
                continue;
            };
            let key = (r.folder, r.uidvalidity);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, set)) => {
                    set.insert(r.uid);
                }
                None => groups.push((key, [r.uid].into_iter().collect())),
            }
        }
        self.with_session(|conn| {
            let mut out = Vec::new();
            for ((path, uidvalidity), uids) in &groups {
                if !conn.examine_for(path, *uidvalidity)? {
                    info!("imap: {path} changed under us; {} queued messages skipped until the next sync", uids.len());
                    continue;
                }
                out.extend(self.fetch_bodies(conn, account, path, *uidvalidity, uids)?);
            }
            Ok(out)
        })
    }

    fn search_folder_scope(query: &str) -> (bool, bool, bool, bool) {
        use overlook_core::search::{parse_query, SearchFilter};
        let parsed = parse_query(query);
        let mut include_trash = false;
        let mut include_spam = false;
        let mut non_empty = 0usize;
        let mut trash_branches = 0usize;
        let mut spam_branches = 0usize;
        for branch in &parsed.branches {
            if branch.is_empty() {
                continue;
            }
            non_empty += 1;
            let mut has_trash = false;
            let mut has_spam = false;
            let mut has_other_in = false;
            for pred in &branch.filters {
                if pred.negated {
                    continue;
                }
                if let SearchFilter::In { mailbox, .. } = &pred.filter {
                    match mailbox.as_str() {
                        "trash" => {
                            include_trash = true;
                            has_trash = true;
                        }
                        "spam" | "junk" => {
                            include_spam = true;
                            has_spam = true;
                        }
                        "anywhere" | "all" => {
                            include_trash = true;
                            include_spam = true;
                            has_other_in = true;
                        }
                        _ => has_other_in = true,
                    }
                }
            }
            if has_trash && !has_spam && !has_other_in {
                trash_branches += 1;
            }
            if has_spam && !has_trash && !has_other_in {
                spam_branches += 1;
            }
        }
        let only_trash = non_empty > 0 && trash_branches == non_empty;
        let only_spam = non_empty > 0 && spam_branches == non_empty;
        (include_trash, include_spam, only_trash, only_spam)
    }

    /// `UID SEARCH` translating plain words and structured search filters folder by folder
    /// (Inbox first; Spam and Trash skipped unless targeted via `in:`), newest UIDs first
    /// within a folder, up to `limit` provider ids.
    fn search_server(&self, account_email: &str, query: &str, limit: usize) -> Result<Vec<ProviderId>, ProviderError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let now_ms = overlook_core::time::now();
        self.with_session(|conn| {
            if conn.folders.is_empty() {
                let listed = conn.list_folders()?;
                let classified = folders::classify(&listed, self.servers.imap.as_ref());
                conn.remember_folders(&classified);
            }
            let criteria = structured_search_criteria_with_limit(
                query,
                account_email,
                conn.caps.non_sync_literal_limit(),
                now_ms,
            );
            if criteria.is_empty() {
                return Ok(Vec::new());
            }
            let (include_trash, include_spam, only_trash, only_spam) = Self::search_folder_scope(query);
            let mut out: Vec<ProviderId> = Vec::new();
            let folders = conn.folders.clone();
            for (path, _) in folders.iter().filter(|(_, kind)| match kind {
                LabelKind::Trash => include_trash && !only_spam,
                LabelKind::Spam => include_spam && !only_trash,
                _ => !only_trash && !only_spam,
            }) {
                let mailbox = match conn.examine(path) {
                    Ok(m) => m,
                    Err(ProviderError::Rejected(_)) => continue,
                    Err(e) => return Err(e),
                };
                if mailbox.exists == 0 {
                    continue;
                }
                let validity = mailbox.uid_validity.unwrap_or(0);
                let hits = match conn.session().uid_search(&criteria) {
                    Ok(hits) => hits,
                    // A server that cannot search this way (charset, TEXT) says so per folder.
                    Err(imap::Error::No(no)) => {
                        warn!("imap: search in {path} refused: {}", no.information);
                        continue;
                    }
                    Err(imap::Error::Bad(bad)) => {
                        warn!("imap: search in {path} rejected: {}", bad.information);
                        continue;
                    }
                    Err(e) => return Err(conn.err(&e)),
                };
                let mut hits: Vec<u32> = hits.into_iter().collect();
                hits.sort_unstable_by(|a, b| b.cmp(a));
                out.extend(hits.into_iter().take(limit - out.len()).map(|uid| MessageRef::provider_id(path, validity, uid)));
                if out.len() >= limit {
                    break;
                }
            }
            Ok(out)
        })
    }

    fn attachment(&self, message: &Message, attachment: &Attachment) -> Result<Vec<u8>, ProviderError> {
        let r = message.provider_id.as_ref().and_then(MessageRef::parse).ok_or_else(|| ProviderError::Rejected("this message has no server copy".into()))?;
        let section = attachment.provider_id.as_ref().map(|p| p.0.clone()).ok_or_else(|| ProviderError::Rejected("this attachment has no section number".into()))?;
        let section_path: Vec<u32> = section.split('.').map(|n| n.parse::<u32>().map_err(|_| ProviderError::Rejected(format!("bad attachment section {section:?}")))).collect::<Result<_, _>>()?;
        self.with_session(|conn| {
            if !conn.examine_for(&r.folder, r.uidvalidity)? {
                return Err(ProviderError::Rejected("the message is no longer in that folder; sync and try again".into()));
            }
            let fetches = match conn.session().uid_fetch(
                r.uid.to_string(),
                format!("(UID BODY.PEEK[{section}]<0.{}> BODY.PEEK[{section}.MIME])", MAX_IMAP_FETCH_BYTES + 1),
            ) {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            let Some(f) = fetches.iter().find(|f| f.uid == Some(r.uid)) else {
                return Err(ProviderError::Rejected("the message is no longer on the server".into()));
            };
            let Some(body) = f.section(&SectionPath::Part(section_path.clone(), None)) else {
                return Err(ProviderError::Rejected("the server returned no data for this attachment".into()));
            };
            if body.len() > MAX_IMAP_FETCH_BYTES {
                return Err(ProviderError::Rejected("this attachment exceeds the 50 MB size limit".into()));
            }
            let mime = f.section(&SectionPath::Part(section_path.clone(), Some(MessageSection::Mime))).unwrap_or_default();
            Ok(decode_part(mime, body))
        })
    }


    // ------------------------------------------------------------------ writes

    /// `messages` grouped by folder and UIDVALIDITY, in first-seen order. Messages without
    /// a server copy (no parseable provider id) are skipped.
    fn groups(messages: &[Message]) -> Vec<((String, u32), Vec<Item>)> {
        let mut groups: Vec<((String, u32), Vec<Item>)> = Vec::new();
        for m in messages {
            let Some(r) = m.provider_id.as_ref().and_then(MessageRef::parse) else { continue };
            let item = Item { id: m.id.clone(), uid: r.uid, rfc_message_id: m.rfc_message_id.clone() };
            let key = (r.folder, r.uidvalidity);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, items)) => items.push(item),
                None => groups.push((key, vec![item])),
            }
        }
        groups
    }

    fn apply_op(&self, account: &Account, op: &PendingOperation, messages: &[Message], labels: &[Label]) -> Result<AppliedChanges, ProviderError> {
        if op.kind.is_calendar() {
            return Err(ProviderError::Rejected("this account has no calendar".into()));
        }
        if op.kind.is_contact() {
            return Err(ProviderError::Rejected("this account cannot store contacts".into()));
        }
        match &op.kind {
            OperationKind::SetRead { read, .. } => self.store_flag(messages, "\\Seen", *read),
            OperationKind::SetStarred { starred, .. } => self.store_flag(messages, "\\Flagged", *starred),
            OperationKind::Archive { .. } => self.move_messages(account, messages, labels, Target::Archive),
            OperationKind::Trash { .. } => self.move_messages(account, messages, labels, Target::Trash),
            OperationKind::Untrash { .. } => self.move_messages(account, messages, labels, Target::Inbox),
            OperationKind::DeleteForever { folder: Some(kind), .. } => self.empty_folder(labels, *kind),
            OperationKind::DeleteForever { provider_ids, .. } => self.delete_forever(provider_ids),
            OperationKind::AddLabel { label_id, .. } => self.move_messages(account, messages, labels, Target::Label(label_id.clone())),
            OperationKind::RemoveLabel { label_id, .. } => self.move_messages(account, messages, labels, Target::RemoveLabel(label_id.clone())),
            OperationKind::SendDraft { .. } => Err(ProviderError::Rejected("drafts are sent through the Outbox".into())),
            _ => Err(ProviderError::Rejected("this account cannot apply that change".into())),
        }
    }

    /// `UID STORE ±FLAGS.SILENT (<flag>)` per folder. A folder that is gone or whose
    /// UIDVALIDITY changed is skipped: those rows are stale and the next cycle replaces them.
    fn store_flag(&self, messages: &[Message], flag: &str, on: bool) -> Result<AppliedChanges, ProviderError> {
        let groups = Self::groups(messages);
        self.with_session(|conn| {
            for ((path, uidvalidity), items) in &groups {
                if !conn.select_for(path, *uidvalidity)? {
                    info!("imap: {path} changed under us; {} flag changes skipped", items.len());
                    continue;
                }
                let uids: BTreeSet<u32> = items.iter().map(|i| i.uid).collect();
                for chunk in uidset::chunks(&uids, FETCH_CHUNK) {
                    if let Err(e) = conn.session().uid_store(&chunk, format!("{}FLAGS.SILENT ({flag})", if on { '+' } else { '-' })) {
                        return Err(conn.err(&e));
                    }
                }
            }
            Ok(AppliedChanges::default())
        })
    }

    /// The path a label maps to, from the labels the sync engine passed in.
    fn label_path<'a>(labels: &'a [Label], id: &LabelId) -> Option<&'a str> {
        labels.iter().find(|l| &l.id == id).and_then(|l| l.provider_id.as_ref()).map(|p| p.0.as_str())
    }

    fn kind_path<'a>(labels: &'a [Label], kind: LabelKind) -> Option<&'a str> {
        labels.iter().find(|l| l.kind == kind).and_then(|l| l.provider_id.as_ref()).map(|p| p.0.as_str())
    }

    /// `INBOX<delimiter>` when every folder lives under the Inbox (Courier, some Dovecot
    /// layouts), so a folder created on demand lands beside the others.
    fn namespace_prefix(labels: &[Label]) -> String {
        let paths = labels.iter().filter(|l| l.kind != LabelKind::Inbox).filter_map(|l| l.provider_id.as_ref()).map(|p| p.0.as_str());
        folders::inbox_namespace_prefix(paths).unwrap_or_default().to_owned()
    }

    /// Where a move goes. `created` is the label to report when the folder has to be made.
    fn resolve_target(&self, account: &Account, target: &Target, labels: &[Label]) -> Result<(Destination, Option<Label>), ProviderError> {
        let policy = self.servers.imap.as_ref();
        let make = |path: String, kind: LabelKind, name: &str| {
            let label = Label { id: folders::label_id(&account.id, &path), account_id: account.id.clone(), kind, name: name.into(), provider_id: Some(ProviderId(path.clone())), color: None, sort_order: labels.len() as i32 };
            (Destination::Path(path), Some(label))
        };
        let known = |path: &str| labels.iter().any(|l| l.provider_id.as_ref().is_some_and(|p| p.0 == path));
        Ok(match target {
            Target::Inbox => (Destination::Path(Self::kind_path(labels, LabelKind::Inbox).unwrap_or("INBOX").to_owned()), None),
            Target::Archive => match policy.and_then(|p| p.archive_folder.clone()).filter(|p| !p.trim().is_empty()) {
                Some(path) if known(&path) => (Destination::Path(path), None),
                Some(path) => make(path, LabelKind::Archive, "Archive"),
                None => match Self::kind_path(labels, LabelKind::Archive) {
                    Some(path) => (Destination::Path(path.to_owned()), None),
                    None => make(format!("{}Archive", Self::namespace_prefix(labels)), LabelKind::Archive, "Archive"),
                },
            },
            Target::Trash => match policy.and_then(|p| p.trash_folder.clone()).filter(|p| !p.trim().is_empty()) {
                Some(path) if known(&path) => (Destination::Path(path), None),
                Some(path) => make(path, LabelKind::Trash, "Trash"),
                None => match Self::kind_path(labels, LabelKind::Trash) {
                    Some(path) => (Destination::Path(path.to_owned()), None),
                    None if policy.is_some_and(|p| p.expunge_on_trash) => (Destination::Expunge, None),
                    None => make(format!("{}Trash", Self::namespace_prefix(labels)), LabelKind::Trash, "Trash"),
                },
            },
            Target::Label(id) | Target::RemoveLabel(id) => match Self::label_path(labels, id) {
                Some(path) => (Destination::Path(path.to_owned()), None),
                None => return Err(ProviderError::Rejected("that label has no folder on the server".into())),
            },
        })
    }

    fn move_messages(&self, account: &Account, messages: &[Message], labels: &[Label], target: Target) -> Result<AppliedChanges, ProviderError> {
        let (destination, created) = self.resolve_target(account, &target, labels)?;
        let inbox = Self::kind_path(labels, LabelKind::Inbox).unwrap_or("INBOX").to_owned();
        let mut groups = Self::groups(messages);
        // Each group moves to one folder: RemoveLabel sends a message in that folder back to
        // the Inbox (or, for the Inbox itself, to the Archive) and leaves the others alone.
        let mut plan: Vec<((String, u32), Vec<Item>, Destination)> = Vec::new();
        for ((path, uidvalidity), items) in groups.drain(..) {
            let dest = match (&target, &destination) {
                (Target::RemoveLabel(_), Destination::Path(removed)) if &path == removed && path.eq_ignore_ascii_case(&inbox) => {
                    let (archive, _) = self.resolve_target(account, &Target::Archive, labels)?;
                    archive
                }
                (Target::RemoveLabel(_), Destination::Path(removed)) if &path == removed => Destination::Path(inbox.clone()),
                (Target::RemoveLabel(_), _) => continue,
                (_, Destination::Path(dest)) if &path == dest => continue,
                (_, dest) => dest.clone(),
            };
            plan.push(((path, uidvalidity), items, dest));
        }
        let created_for_archive = matches!(target, Target::RemoveLabel(_)).then(|| self.resolve_target(account, &Target::Archive, labels).ok().and_then(|(_, l)| l)).flatten();
        let new_label = created.or(created_for_archive);
        if plan.is_empty() {
            return Ok(AppliedChanges::default());
        }
        let label_for = |path: &str| labels.iter().find(|l| l.provider_id.as_ref().is_some_and(|p| p.0 == path)).map(|l| l.id.clone()).unwrap_or_else(|| folders::label_id(&account.id, path));
        self.with_session(|conn| {
            let mut changes = AppliedChanges::default();
            for ((path, uidvalidity), items, dest) in &plan {
                if !conn.select_for(path, *uidvalidity)? {
                    info!("imap: {path} changed under us; {} messages not moved (the next sync resolves them)", items.len());
                    continue;
                }
                match dest {
                    Destination::Expunge => {
                        let uids: BTreeSet<u32> = items.iter().map(|i| i.uid).collect();
                        Self::delete_and_expunge(conn, &uids)?;
                    }
                    Destination::Path(dest) => {
                        let may_create = new_label.as_ref().is_some_and(|l| l.provider_id.as_ref().is_some_and(|p| p.0 == *dest));
                        let moved = self.move_group(conn, path, items, dest, may_create)?;
                        let label = label_for(dest);
                        changes.provider_ids.extend(moved.into_iter().map(|(id, pid)| (id, pid, label.clone())));
                    }
                }
            }
            if let Some(label) = &new_label {
                if changes.provider_ids.iter().any(|(_, _, l)| l == &label.id) {
                    changes.labels.push(label.clone());
                }
            }
            Ok(changes)
        })
    }

    /// The server's hierarchy delimiter for `path`'s level: the delimiter `LIST` reports for
    /// that folder (or for any folder, at the top level), else "/".
    fn delimiter_for(conn: &mut Conn, path: Option<&str>) -> Result<(String, Vec<FolderInfo>), ProviderError> {
        let folders = conn.list_folders()?;
        let delimiter = path
            .and_then(|p| folders.iter().find(|f| f.path == p))
            .or_else(|| folders.iter().find(|f| f.delimiter.as_deref().is_some_and(|d| !d.is_empty())))
            .and_then(|f| f.delimiter.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "/".to_owned());
        Ok((delimiter, folders))
    }

    /// The label a user folder at `path` will have after the next listing.
    fn user_label(account: &Account, path: &str, delimiter: &str, labels: &[Label], sort_order: i32) -> Label {
        let info = FolderInfo { path: path.to_owned(), delimiter: Some(delimiter.to_owned()), attributes: Vec::new(), subscribed: true };
        let namespace = !Self::namespace_prefix(labels).is_empty();
        Label { id: folders::label_id(&account.id, path), account_id: account.id.clone(), kind: LabelKind::User, name: info.display_name_in(namespace), provider_id: Some(ProviderId(path.to_owned())), color: None, sort_order }
    }

    /// Moves the session off `path` before it is renamed or deleted. `EXAMINE INBOX` rather
    /// than `CLOSE`, which would expunge messages flagged `\Deleted` elsewhere.
    /// A folder inside `path` is left too: renaming a parent renames its children.
    fn leave_folder(conn: &mut Conn, path: &str) -> Result<(), ProviderError> {
        let inside = |s: &str| s == path || s.strip_prefix(path).is_some_and(|rest| rest.starts_with(['/', '.']));
        if conn.selected.as_ref().is_some_and(|s| inside(&s.path)) {
            conn.open("INBOX", false)?;
        }
        Ok(())
    }

    /// Renames `old` to `new` on the server (the folders inside go with it), and returns
    /// every folder that changed, `label` first. The next listing keeps their cursors.
    fn rename_path(conn: &mut Conn, account: &Account, label: &Label, (old, new): (&str, &str), delimiter: &str, folders: &[FolderInfo], labels: &[Label]) -> Result<Vec<RenamedFolder>, ProviderError> {
        Self::leave_folder(conn, old)?;
        if let Err(e) = conn.session().rename(old, new) {
            return Err(conn.err(&e));
        }
        let _ = conn.session().unsubscribe(old);
        let _ = conn.session().subscribe(new);
        let sort_order = labels.iter().find(|l| l.id == label.id).map(|l| l.sort_order).unwrap_or(label.sort_order);
        let mut changed = vec![RenamedFolder { old: label.clone(), new: Self::user_label(account, new, delimiter, labels, sort_order) }];
        let mut paths = vec![(old.to_owned(), new.to_owned())];
        let inner = format!("{old}{delimiter}");
        for f in folders.iter().filter(|f| f.path.starts_with(&inner)) {
            let moved = format!("{new}{}", &f.path[old.len()..]);
            if let Some(was) = labels.iter().find(|l| l.provider_id.as_ref().is_some_and(|p| p.0 == f.path)) {
                let now = Self::user_label(account, &moved, delimiter, labels, was.sort_order);
                changed.push(RenamedFolder { old: was.clone(), new: Label { kind: was.kind, color: was.color.clone(), ..now } });
            }
            paths.push((f.path.clone(), moved));
        }
        conn.renamed.extend(paths);
        conn.drafts_path = None;
        conn.relist_pending = true;
        Ok(changed)
    }

    fn make_folder(&self, account: &Account, name: &str, parent: Option<&Label>, labels: &[Label]) -> Result<Label, ProviderError> {
        let parent_path = parent.and_then(|p| p.provider_id.as_ref()).map(|p| p.0.clone());
        self.with_session_once(|conn| {
            let (delimiter, folders) = Self::delimiter_for(conn, parent_path.as_deref())?;
            if let Some(problem) = folder_name_problem(name, &delimiter) {
                return Err(ProviderError::Rejected(problem));
            }
            if let Some(p) = parent_path.as_deref().and_then(|p| folders.iter().find(|f| f.path == p)).filter(|f| !f.allows_children()) {
                let shown = parent.map(|l| l.name.as_str()).unwrap_or(p.path.as_str());
                return Err(ProviderError::Rejected(format!("This server doesn’t allow folders inside “{shown}”.")));
            }
            let leaf = folders::encode_mutf7(name);
            let path = match &parent_path {
                Some(p) => format!("{p}{delimiter}{leaf}"),
                None => format!("{}{leaf}", Self::namespace_prefix(labels)),
            };
            if folders.iter().any(|f| f.path.eq_ignore_ascii_case(&path)) {
                return Err(ProviderError::Rejected(format!("There is already a folder called “{name}” there.")));
            }
            if let Err(e) = conn.session().create(&path) {
                return Err(conn.err(&e));
            }
            // Most servers list new folders without a subscription, but some clients
            // (and some servers' LIST) only show subscribed ones.
            let _ = conn.session().subscribe(&path);
            conn.relist_pending = true;
            info!("imap: created folder {path}");
            Ok(Self::user_label(account, &path, &delimiter, labels, labels.len() as i32))
        })
    }

    fn move_user_folder(&self, account: &Account, label: &Label, parent: Option<&Label>, labels: &[Label]) -> Result<Vec<RenamedFolder>, ProviderError> {
        let Some(old) = label.provider_id.as_ref().filter(|_| label.kind == LabelKind::User).map(|p| p.0.clone()) else {
            return Err(ProviderError::Rejected("only your own folders can be moved".into()));
        };
        let parent_path = match parent {
            // Trash takes deleted folders, so they can be restored.
            Some(p) if matches!(p.kind, LabelKind::User | LabelKind::Container | LabelKind::Inbox | LabelKind::Trash) => Some(p.provider_id.as_ref().map(|id| id.0.clone()).ok_or_else(|| ProviderError::Rejected("that folder isn’t on the server yet".into()))?),
            Some(_) => return Err(ProviderError::Rejected("folders can go only inside your own folders, folder-only parents, the Inbox or Trash".into())),
            None => None,
        };
        self.with_session_once(|conn| {
            let (delimiter, folders) = Self::delimiter_for(conn, Some(&old))?;
            let leaf = old.rsplit_once(delimiter.as_str()).map(|(_, leaf)| leaf).unwrap_or(&old).to_owned();
            if let Some(p) = &parent_path {
                if p == &old || p.starts_with(&format!("{old}{delimiter}")) {
                    return Err(ProviderError::Rejected(format!("“{}” can’t go inside itself.", label.name)));
                }
                if folders.iter().find(|f| &f.path == p).is_some_and(|f| !f.allows_children()) {
                    let shown = parent.map(|l| l.name.as_str()).unwrap_or(p.as_str());
                    return Err(ProviderError::Rejected(format!("This server doesn’t allow folders inside “{shown}”.")));
                }
            }
            let new = match &parent_path {
                Some(p) => format!("{p}{delimiter}{leaf}"),
                None => format!("{}{leaf}", Self::namespace_prefix(labels)),
            };
            if new == old {
                return Ok(Vec::new());
            }
            if folders.iter().any(|f| f.path.eq_ignore_ascii_case(&new)) {
                return Err(ProviderError::Rejected(format!("There is already a folder called “{}” there.", folders::decode_mutf7(&leaf))));
            }
            let changed = Self::rename_path(conn, account, label, (&old, &new), &delimiter, &folders, labels)?;
            info!("imap: moved folder {old} to {new}");
            Ok(changed)
        })
    }

    fn rename_user_folder(&self, account: &Account, label: &Label, name: &str, labels: &[Label]) -> Result<Vec<RenamedFolder>, ProviderError> {
        let Some(old) = label.provider_id.as_ref().filter(|_| label.kind == LabelKind::User).map(|p| p.0.clone()) else {
            return Err(ProviderError::Rejected("only your own folders can be renamed".into()));
        };
        self.with_session_once(|conn| {
            let (delimiter, folders) = Self::delimiter_for(conn, Some(&old))?;
            if let Some(problem) = folder_name_problem(name, &delimiter) {
                return Err(ProviderError::Rejected(problem));
            }
            let leaf = folders::encode_mutf7(name);
            let new = match old.rsplit_once(delimiter.as_str()) {
                Some((parent, _)) => format!("{parent}{delimiter}{leaf}"),
                None => leaf,
            };
            if new == old {
                return Ok(Vec::new());
            }
            if folders.iter().any(|f| f.path.eq_ignore_ascii_case(&new) && !f.path.eq_ignore_ascii_case(&old)) {
                return Err(ProviderError::Rejected(format!("There is already a folder called “{name}” there.")));
            }
            let changed = Self::rename_path(conn, account, label, (&old, &new), &delimiter, &folders, labels)?;
            info!("imap: renamed folder {old} to {new}");
            Ok(changed)
        })
    }

    fn delete_user_folder(&self, label: &Label) -> Result<(), ProviderError> {
        let Some(path) = label.provider_id.as_ref().filter(|_| label.kind == LabelKind::User).map(|p| p.0.clone()) else {
            return Err(ProviderError::Rejected("only your own folders can be deleted".into()));
        };
        self.with_session_once(|conn| {
            Self::leave_folder(conn, &path)?;
            if let Err(e) = conn.session().delete(&path) {
                return Err(conn.err(&e));
            }
            let _ = conn.session().unsubscribe(&path);
            conn.drafts_path = None;
            conn.relist_pending = true;
            info!("imap: deleted folder {path}");
            Ok(())
        })
    }

    /// "Empty Folder": `\Deleted` + expunge by the provider ids the operation carries (the
    /// local rows are already gone). A folder that is gone or whose UIDVALIDITY changed is
    /// skipped: its UIDs no longer name these messages.
    fn delete_forever(&self, provider_ids: &[ProviderId]) -> Result<AppliedChanges, ProviderError> {
        let mut groups: Vec<((String, u32), BTreeSet<u32>)> = Vec::new();
        for r in provider_ids.iter().filter_map(MessageRef::parse) {
            let key = (r.folder, r.uidvalidity);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, uids)) => {
                    uids.insert(r.uid);
                }
                None => groups.push((key, BTreeSet::from([r.uid]))),
            }
        }
        if groups.is_empty() {
            return Ok(AppliedChanges::default());
        }
        self.with_session(|conn| {
            for ((path, uidvalidity), uids) in &groups {
                if !conn.select_for(path, *uidvalidity)? {
                    info!("imap: {path} changed under us; {} permanent deletes skipped", uids.len());
                    continue;
                }
                Self::delete_and_expunge(conn, uids)?;
            }
            Ok(AppliedChanges::default())
        })
    }

    /// Empties the folder of `kind` on the server: every message in it, not only the ones
    /// the client has downloaded (a snapshot caches a few of Trash and Junk).
    fn empty_folder(&self, labels: &[Label], kind: LabelKind) -> Result<AppliedChanges, ProviderError> {
        let Some(path) = Self::kind_path(labels, kind) else {
            return Err(ProviderError::Rejected("that folder is not on the server".into()));
        };
        self.with_session(|conn| {
            let mailbox = conn.select(path)?;
            if mailbox.exists > 0 {
                if let Err(e) = conn.session().uid_store("1:*", "+FLAGS.SILENT (\\Deleted)") {
                    return Err(conn.err(&e));
                }
                if let Err(e) = conn.session().expunge() {
                    return Err(conn.err(&e));
                }
            }
            Ok(AppliedChanges::default())
        })
    }

    /// `\Deleted` + `UID EXPUNGE` (plain `EXPUNGE` without UIDPLUS).
    fn delete_and_expunge(conn: &mut Conn, uids: &BTreeSet<u32>) -> Result<(), ProviderError> {
        let uidplus = conn.caps.uidplus;
        for chunk in uidset::chunks(uids, FETCH_CHUNK) {
            if let Err(e) = conn.session().uid_store(&chunk, "+FLAGS.SILENT (\\Deleted)") {
                return Err(conn.err(&e));
            }
            if uidplus {
                if let Err(e) = conn.session().uid_expunge(&chunk) {
                    return Err(conn.err(&e));
                }
            }
        }
        if !uidplus {
            if let Err(e) = conn.session().expunge() {
                return Err(conn.err(&e));
            }
        }
        Ok(())
    }

    /// Moves `items` from the open folder `source` to `dest` and returns the new provider
    /// id of every message it could account for. A target the server says to create is
    /// created when `may_create` (the Archive or Trash folder made on demand) and
    /// `Rejected` otherwise. A message the server no longer has in `source` (moved by an
    /// interrupted attempt) or that came back without `COPYUID` is looked up in `dest` by
    /// its Message-ID.
    fn move_group(&self, conn: &mut Conn, source: &str, items: &[Item], dest: &str, may_create: bool) -> Result<Vec<(MessageId, ProviderId)>, ProviderError> {
        let uids: BTreeSet<u32> = items.iter().map(|i| i.uid).collect();
        let quoted = quote_mailbox(dest);
        let mut mapping: HashMap<u32, (u32, u32)> = HashMap::new();
        for chunk in uidset::chunks(&uids, FETCH_CHUNK) {
            let command = if conn.caps.move_ { format!("UID MOVE {chunk} {quoted}") } else { format!("UID COPY {chunk} {quoted}") };
            let copyuid = match conn.run_copyuid(&command) {
                Ok(c) => c,
                Err(imap::Error::No(no)) if may_create && no.code == Some(ResponseCode::TryCreate) => {
                    conn.create_folder(dest)?;
                    match conn.run_copyuid(&command) {
                        Ok(c) => c,
                        Err(e) => return Err(conn.err(&e)),
                    }
                }
                Err(e) => return Err(conn.err(&e)),
            };
            if !conn.caps.move_ {
                let set: BTreeSet<u32> = uidset::decode(&chunk);
                Self::delete_and_expunge(conn, &set)?;
            }
            if let Some((validity, from, to)) = copyuid {
                for (f, t) in from.into_iter().zip(to) {
                    mapping.insert(f, (validity, t));
                }
            }
        }
        let mut out: Vec<(MessageId, ProviderId)> = Vec::new();
        let mut unresolved: Vec<&Item> = Vec::new();
        for item in items {
            match mapping.get(&item.uid) {
                Some((validity, uid)) => out.push((item.id.clone(), MessageRef::provider_id(dest, *validity, *uid))),
                None => unresolved.push(item),
            }
        }
        if unresolved.iter().any(|i| i.rfc_message_id.is_some()) {
            let validity = conn.select(dest)?.uid_validity.unwrap_or(0);
            for item in unresolved {
                let Some(rfc) = &item.rfc_message_id else { continue };
                if let Some(uid) = conn.find_by_message_id(rfc)? {
                    out.push((item.id.clone(), MessageRef::provider_id(dest, validity, uid)));
                }
            }
        }
        info!("imap: moved {} of {} messages from {source} to {dest}", out.len(), items.len());
        Ok(out)
    }

    // ----------------------------------------------------------------- sending

    fn set_phase(&self, draft: &Draft, phase: SendPhase) {
        if let Ok(mut phases) = self.send_phases.lock() {
            phases.insert(draft.id.0.clone(), phase);
        }
    }

    /// The Sent folder: the policy override, then the last listing, then a fresh `LIST`.
    fn sent_folder(&self, conn: &mut Conn) -> Result<Option<String>, ProviderError> {
        if let Some(path) = self.servers.imap.as_ref().and_then(|p| p.sent_folder.clone()).filter(|p| !p.trim().is_empty()) {
            return Ok(Some(path));
        }
        if conn.sent_path.is_none() {
            let listed = conn.list_folders()?;
            let classified = folders::classify(&listed, self.servers.imap.as_ref());
            conn.sent_path = classified.iter().find(|(_, k)| *k == LabelKind::Sent).map(|(f, _)| f.path.clone());
        }
        Ok(conn.sent_path.clone())
    }

    fn send_draft(&self, account: &Account, draft: &Draft, context: SendContext) -> Result<SentReceipt, ProviderError> {
        let rfc_id = draft_message_id(draft);
        let raw = crate::build_raw_with_font(account, draft, context.in_reply_to.as_ref(), &rfc_id, context.outgoing_font.as_ref()).map_err(ProviderError::Rejected)?;
        let recipients: Vec<String> = draft.to.iter().chain(&draft.cc).chain(&draft.bcc).map(|a| a.email.trim().to_owned()).filter(|e| !e.is_empty()).collect();
        let transport = smtp::Transport::new(self.servers.outgoing.clone(), self.outgoing_credential()).with_timeout(self.timeout);
        self.set_phase(draft, SendPhase::BeforeData);
        match transport.send(&account.email, &recipients, &raw) {
            Ok(reply) => info!("smtp: {} accepted {:?}: {reply}", self.servers.outgoing.host, draft.display_subject()),
            Err(ProviderError::Uncertain) => {
                self.set_phase(draft, SendPhase::AfterData);
                return Err(ProviderError::Uncertain);
            }
            Err(e) => return Err(e),
        }
        self.set_phase(draft, SendPhase::Accepted);

        // The Sent copy: APPEND the same bytes; APPENDUID names the server copy. A server
        // that files its own copy gets a few seconds to do so first. Release `self.conn`
        // between poll sleeps so other IMAP operations aren't blocked during the wait.
        let from_labels = Self::kind_path(&context.labels, LabelKind::Sent).map(str::to_owned);
        let server_files_sent = self.server_files_sent();
        let appended: Result<Option<ProviderId>, ProviderError> = (|| {
            let path = match from_labels.clone() {
                Some(p) => Some(p),
                None => self.with_session(|conn| self.sent_folder(conn))?,
            };
            let Some(path) = path else { return Ok(None) };
            let find_in_sent = || {
                self.with_session(|conn| {
                    let validity = conn.select(&path)?.uid_validity.unwrap_or(0);
                    Ok(conn.find_by_message_id(&rfc_id)?.map(|uid| MessageRef::provider_id(&path, validity, uid)))
                })
            };
            if let Some(pid) = find_in_sent()? {
                return Ok(Some(pid));
            }
            if server_files_sent {
                let deadline = std::time::Instant::now() + self.server_copy_wait;
                while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()).filter(|d| !d.is_zero()) {
                    std::thread::sleep(left.min(SERVER_COPY_POLL));
                    if let Some(pid) = find_in_sent()? {
                        debug!("imap: {} filed its own Sent copy", self.servers.outgoing.host);
                        return Ok(Some(pid));
                    }
                }
                info!("imap: no Sent copy from {} after {:?}; appending one", self.servers.outgoing.host, self.server_copy_wait);
            }
            self.with_session(|conn| {
                // Re-check before APPEND so a reopened session never duplicates a message
                // whose APPEND reply was lost.
                let validity = conn.select(&path)?.uid_validity.unwrap_or(0);
                if let Some(uid) = conn.find_by_message_id(&rfc_id)? {
                    return Ok(Some(MessageRef::provider_id(&path, validity, uid)));
                }
                let result = conn.session().append(&path, &raw).flag(Flag::Seen).finish();
                match result {
                    Ok(appended) => {
                        let uid = appended.uids.as_ref().and_then(|u| u.first()).map(|m| match m {
                            UidSetMember::Uid(u) => *u,
                            UidSetMember::UidRange(r) => *r.start(),
                        });
                        match (appended.uid_validity, uid) {
                            (Some(validity), Some(uid)) => Ok(Some(MessageRef::provider_id(&path, validity, uid))),
                            // No UIDPLUS: look the copy up by its Message-ID.
                            _ => Ok(conn.find_by_message_id(&rfc_id)?.map(|uid| MessageRef::provider_id(&path, validity, uid))),
                        }
                    }
                    Err(e) => Err(conn.err(&e)),
                }
            })
        })();
        let provider_id = match appended {
            Ok(Some(pid)) => pid,
            Ok(None) => {
                warn!("imap: no Sent folder; keeping a local copy of {:?}", draft.display_subject());
                ProviderId(format!("{LOCAL_PLACEHOLDER}{rfc_id}"))
            }
            Err(e) => {
                warn!("imap: the message was sent but could not be copied to Sent ({e}); keeping a local copy");
                ProviderId(format!("{LOCAL_PLACEHOLDER}{rfc_id}"))
            }
        };
        let sent_label = context.sent_label.clone().or_else(|| from_labels.as_ref().map(|p| folders::label_id(&account.id, p)));
        let mut message = crate::sample::sent_message_with_font(account, draft, context.in_reply_to.as_ref(), &provider_id, &rfc_id, sent_label.as_ref(), now(), context.outgoing_font.as_ref());
        message.id = Self::local_id(account);
        if let Some(source) = &context.in_reply_to {
            message.in_reply_to = source.rfc_message_id.clone();
            message.references = source.references.iter().cloned().chain(source.rfc_message_id.clone()).collect();
        }
        Ok(SentReceipt { provider_id, rfc_message_id: Some(rfc_id), message })
    }

    fn reconcile(&self, draft: &Draft) -> Result<SendOutcome, ProviderError> {
        let rfc_id = draft_message_id(draft);
        let found = self.with_session(|conn| {
            let Some(path) = self.sent_folder(conn)? else { return Ok(None) };
            let validity = conn.select(&path)?.uid_validity.unwrap_or(0);
            Ok(conn.find_by_message_id(&rfc_id)?.map(|uid| MessageRef::provider_id(&path, validity, uid)))
        })?;
        if let Some(pid) = found {
            return Ok(SendOutcome::Delivered(pid));
        }
        let phase = self.send_phases.lock().ok().and_then(|p| p.get(&draft.id.0).copied());
        Ok(match phase {
            Some(SendPhase::BeforeData) => SendOutcome::NotDelivered,
            // After DATA, or a previous run of the app: the server may have queued it.
            _ => SendOutcome::Unknown,
        })
    }

    fn raw(&self, message: &Message) -> Result<Vec<u8>, ProviderError> {
        let r = message.provider_id.as_ref().and_then(MessageRef::parse).ok_or_else(|| ProviderError::Rejected("this message has no server copy".into()))?;
        self.with_session(|conn| {
            if !conn.examine_for(&r.folder, r.uidvalidity)? {
                return Err(ProviderError::Rejected("the message is no longer in that folder".into()));
            }
            let fetches = match conn.session().uid_fetch(r.uid.to_string(), format!("(UID BODY.PEEK[]<0.{}>)", MAX_IMAP_FETCH_BYTES + 1)) {
                Ok(f) => f,
                Err(e) => return Err(conn.err(&e)),
            };
            let body = fetches
                .iter()
                .find(|f| f.uid == Some(r.uid))
                .and_then(|f| f.body())
                .ok_or_else(|| ProviderError::Rejected("the message is no longer on the server".into()))?;
            if body.len() > MAX_IMAP_FETCH_BYTES {
                return Err(ProviderError::Rejected("this message exceeds the 50 MB size limit".into()));
            }
            Ok(body.to_vec())
        })
    }
}


/// One message of a write operation, inside its folder group.
#[derive(Debug, Clone)]
struct Item {
    id: MessageId,
    uid: u32,
    rfc_message_id: Option<String>,
}

/// What a move operation asks for, before folder resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Inbox,
    Archive,
    Trash,
    Label(LabelId),
    RemoveLabel(LabelId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Destination {
    Path(String),
    /// No Trash folder and the policy says expunge: `\Deleted` + `UID EXPUNGE`.
    Expunge,
}

/// A mailbox name as a quoted string (RFC 3501 `quoted`), for commands the `imap` crate
/// passes through unquoted. Strips control characters (including `\r`, `\n`, `\0`) which
/// RFC 3501 forbids inside `QUOTED-CHAR`.
fn quote_mailbox(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `SEARCH` criteria for `words`: `TEXT "<word>"` per word (all must match). Non-ASCII words
/// need `CHARSET UTF-8` and a literal, which is only sent when the server takes
/// non-synchronising literals (`{n+}`); otherwise those words are left out. Empty when
/// nothing can be searched.
/// Translates structured search filters and text terms into RFC 3501 `SEARCH` criteria.
pub fn structured_search_criteria(
    query: &str,
    account_email: &str,
    literal_plus: bool,
    now_ms: overlook_core::time::Timestamp,
) -> String {
    structured_search_criteria_with_limit(
        query,
        account_email,
        literal_plus.then_some(usize::MAX),
        now_ms,
    )
}

pub fn structured_search_criteria_with_limit(
    query: &str,
    account_email: &str,
    literal_limit: Option<usize>,
    now_ms: overlook_core::time::Timestamp,
) -> String {
    use jiff::ToSpan;
    use overlook_core::search::{
        parse_query, resolve_date_range, resolve_relative_duration_ms, HasFilter, IsFilter, SearchFilter,
    };

    let parsed = parse_query(query);
    if parsed.is_empty() {
        return String::new();
    }
    if parsed.is_plain_positive_text_only() {
        let words: Vec<String> = query
            .split_whitespace()
            .map(|w| w.trim_matches('"').to_owned())
            .filter(|w| !w.is_empty())
            .collect();
        return search_criteria_with_limit(&words, literal_limit);
    }

    let mut non_ascii = false;
    let encode_str = |s: &str, non_ascii: &mut bool| -> Option<String> {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return None;
        }
        if clean.is_ascii() {
            Some(quote_mailbox(&clean))
        } else if literal_limit.is_some_and(|max| clean.len() <= max) {
            *non_ascii = true;
            Some(format!("{{{}+}}\r\n{}", clean.len(), clean))
        } else {
            None
        }
    };
    let resolve_person = |pattern: &str| -> String {
        if pattern.eq_ignore_ascii_case("me") && !account_email.is_empty() {
            account_email.to_owned()
        } else {
            pattern.to_owned()
        }
    };
    let format_imap_date = |d: jiff::civil::Date| -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let m = MONTHS[(d.month() as usize).saturating_sub(1).min(11)];
        format!("{:02}-{m}-{:04}", d.day(), d.year())
    };
    let shift_date = |ts: overlook_core::time::Timestamp, days: i64| -> jiff::civil::Date {
        let d = overlook_core::tz::local_date(ts);
        d.checked_add(days.days()).unwrap_or(d)
    };

    let non_empty_branches = parsed.branches.iter().filter(|b| !b.is_empty()).count();
    let mut branch_exprs: Vec<String> = Vec::new();
    for branch in &parsed.branches {
        if branch.is_empty() {
            continue;
        }
        let mut terms: Vec<String> = Vec::new();
        for t in &branch.terms {
            if let Some(arg) = encode_str(&t.value, &mut non_ascii) {
                let crit = format!("TEXT {arg}");
                terms.push(if t.negated { format!("NOT ({crit})") } else { crit });
            }
        }
        for pred in &branch.filters {
            // Date filters handle negation directly so ±1 day timezone-skew padding always widens
            // the IMAP superset rather than narrowing it under NOT (...).
            let direct: Option<String> = match &pred.filter {
                SearchFilter::After { raw } => resolve_date_range(raw, now_ms).map(|(s, _)| {
                    if pred.negated {
                        format!("BEFORE {}", format_imap_date(shift_date(s, 1)))
                    } else {
                        format!("SINCE {}", format_imap_date(shift_date(s, -1)))
                    }
                }),
                SearchFilter::Before { raw } => resolve_date_range(raw, now_ms).map(|(s, _)| {
                    if pred.negated {
                        format!("SINCE {}", format_imap_date(shift_date(s, -1)))
                    } else {
                        format!("BEFORE {}", format_imap_date(shift_date(s, 1)))
                    }
                }),
                SearchFilter::On { raw } => resolve_date_range(raw, now_ms).and_then(|(s, e)| {
                    if pred.negated {
                        let s_pad = shift_date(s, 1);
                        let e_pad = shift_date(e, -1);
                        (s_pad < e_pad).then(|| {
                            format!(
                                "OR (BEFORE {}) (SINCE {})",
                                format_imap_date(s_pad),
                                format_imap_date(e_pad)
                            )
                        })
                    } else {
                        Some(format!(
                            "SINCE {} BEFORE {}",
                            format_imap_date(shift_date(s, -1)),
                            format_imap_date(shift_date(e, 1))
                        ))
                    }
                }),
                SearchFilter::NewerThan { raw } => resolve_relative_duration_ms(raw).map(|d| {
                    let cutoff = now_ms.saturating_sub(d);
                    if pred.negated {
                        // !< cutoff -> < cutoff: +1 day for inclusive cutoff date, +1 day for timezone skew.
                        format!("BEFORE {}", format_imap_date(shift_date(cutoff, 2)))
                    } else {
                        format!("SINCE {}", format_imap_date(shift_date(cutoff, -1)))
                    }
                }),
                SearchFilter::OlderThan { raw } => resolve_relative_duration_ms(raw).map(|d| {
                    let cutoff = now_ms.saturating_sub(d);
                    if pred.negated {
                        format!("SINCE {}", format_imap_date(shift_date(cutoff, -1)))
                    } else {
                        // IMAP BEFORE excludes the date itself: +1 day includes the cutoff date, +1 day pads timezone skew.
                        format!("BEFORE {}", format_imap_date(shift_date(cutoff, 2)))
                    }
                }),
                _ => None,
            };
            if let Some(d) = direct {
                terms.push(d);
                continue;
            }

            let crit: Option<String> = match &pred.filter {
                SearchFilter::From { raw, .. } => encode_str(&resolve_person(raw), &mut non_ascii).map(|v| format!("FROM {v}")),
                SearchFilter::To { raw, .. } => encode_str(&resolve_person(raw), &mut non_ascii).map(|v| format!("TO {v}")),
                SearchFilter::Cc { raw, .. } => encode_str(&resolve_person(raw), &mut non_ascii).map(|v| format!("CC {v}")),
                SearchFilter::Bcc { raw, .. } => encode_str(&resolve_person(raw), &mut non_ascii).map(|v| format!("BCC {v}")),
                SearchFilter::Participant { raw, .. } => encode_str(&resolve_person(raw), &mut non_ascii)
                    .map(|v| format!("(OR FROM {v} (OR TO {v} CC {v}))")),
                SearchFilter::Subject { raw, .. } => encode_str(raw, &mut non_ascii).map(|v| format!("SUBJECT {v}")),
                SearchFilter::Filename { raw, .. } => encode_str(raw, &mut non_ascii).map(|v| format!("TEXT {v}")),
                SearchFilter::Has { kind, .. } => match kind {
                    HasFilter::Star => Some("FLAGGED".to_owned()),
                    HasFilter::Attachment | HasFilter::Invite => None,
                },
                SearchFilter::Is { kind, .. } => match kind {
                    IsFilter::Unread => Some("UNSEEN".to_owned()),
                    IsFilter::Read => Some("SEEN".to_owned()),
                    IsFilter::Starred => Some("FLAGGED".to_owned()),
                    IsFilter::Important | IsFilter::Sent | IsFilter::Snoozed => None,
                },
                SearchFilter::In { .. }
                | SearchFilter::After { .. }
                | SearchFilter::Before { .. }
                | SearchFilter::On { .. }
                | SearchFilter::NewerThan { .. }
                | SearchFilter::OlderThan { .. } => None,
                SearchFilter::Larger { bytes, .. } => Some(format!("LARGER {bytes}")),
                SearchFilter::Smaller { bytes, .. } => Some(format!("SMALLER {bytes}")),
            };
            if let Some(c) = crit {
                terms.push(if pred.negated { format!("NOT ({c})") } else { c });
            }
        }
        if terms.is_empty() {
            // If any OR branch cannot be represented in IMAP, omit the whole OR query
            // instead of dropping that branch and narrowing results.
            if non_empty_branches > 1 {
                return String::new();
            }
        } else {
            branch_exprs.push(terms.join(" "));
        }
    }

    if branch_exprs.is_empty() {
        return String::new();
    }
    let body = if branch_exprs.len() == 1 {
        branch_exprs.pop().unwrap()
    } else {
        let mut iter = branch_exprs.into_iter().rev();
        let mut acc = iter.next().unwrap();
        for b in iter {
            acc = format!("OR ({b}) ({acc})");
        }
        acc
    };
    format!("{}{body}", if non_ascii { "CHARSET UTF-8 " } else { "" })
}

pub fn search_criteria(words: &[String], literal_plus: bool) -> String {
    search_criteria_with_limit(words, literal_plus.then_some(usize::MAX))
}

pub fn search_criteria_with_limit(words: &[String], literal_limit: Option<usize>) -> String {
    let mut terms: Vec<String> = Vec::new();
    let mut non_ascii = false;
    for word in words {
        let clean: String = word.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            continue;
        }
        if clean.is_ascii() {
            terms.push(format!("TEXT {}", quote_mailbox(&clean)));
        } else if literal_limit.is_some_and(|max| clean.len() <= max) {
            non_ascii = true;
            terms.push(format!("TEXT {{{}+}}\r\n{}", clean.len(), clean));
        }
    }
    if terms.is_empty() {
        return String::new();
    }
    format!("{}{}", if non_ascii { "CHARSET UTF-8 " } else { "" }, terms.join(" "))
}

fn expand_uid_set(set: &[UidSetMember]) -> Vec<u32> {
    let mut out = Vec::new();
    for m in set {
        if out.len() >= FETCH_CHUNK {
            break;
        }
        match m {
            UidSetMember::Uid(u) => out.push(*u),
            UidSetMember::UidRange(r) => {
                if r.start() <= r.end() {
                    let remaining = FETCH_CHUNK - out.len();
                    out.extend(r.clone().take(remaining));
                }
            }
        }
    }
    out
}

/// The `COPYUID` code in a command's response lines (untagged `OK` for `MOVE`, the tagged
/// `OK` for `COPY`): `(uidvalidity, source uids, destination uids)`.
pub fn parse_copyuid(mut lines: &[u8]) -> Option<(u32, Vec<u32>, Vec<u32>)> {
    while !lines.is_empty() {
        let Ok((rest, response)) = imap_proto::parser::parse_response(lines) else { return None };
        let code = match response {
            Response::Done { code, .. } | Response::Data { code, .. } => code,
            _ => None,
        };
        if let Some(ResponseCode::CopyUid(validity, from, to)) = code {
            return Some((validity, expand_uid_set(&from), expand_uid_set(&to)));
        }
        lines = rest;
    }
    None
}

/// Decodes a fetched body part using its MIME headers (transfer encoding, charset) through
/// the shared parser. Falls back to the raw bytes when the headers are unusable.
pub fn decode_part(mime_headers: &[u8], body: &[u8]) -> Vec<u8> {
    let headers = mime_headers.trim_ascii_end();
    if headers.trim_ascii().is_empty() {
        return body.to_vec();
    }
    // Fast path for non-text binary parts: avoid concatenating headers+body and parsing a
    // multi-megabyte attachment through `mail_parser`.
    let header_text = String::from_utf8_lossy(headers);
    let mut is_text = false;
    let mut encoding: Option<&str> = None;
    for line in header_text.lines() {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("Content-Type") {
                is_text = value.trim().to_ascii_lowercase().starts_with("text/");
            } else if name.eq_ignore_ascii_case("Content-Transfer-Encoding") {
                encoding = Some(value.trim());
            }
        }
    }
    if !is_text {
        if let Some(enc) = encoding {
            if enc.eq_ignore_ascii_case("base64") {
                use base64::Engine;
                let cleaned: Vec<u8> = body.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&cleaned) {
                    return decoded;
                }
            } else if enc.eq_ignore_ascii_case("7bit") || enc.eq_ignore_ascii_case("8bit") || enc.eq_ignore_ascii_case("binary") {
                return body.to_vec();
            }
        }
    }
    let mut raw = Vec::with_capacity(headers.len() + 4 + body.len());
    raw.extend_from_slice(headers);
    raw.extend_from_slice(b"\r\n\r\n");
    raw.extend_from_slice(body);
    let Some(parsed) = mail_parser::MessageParser::default().parse(&raw) else { return body.to_vec() };
    match parsed.parts.into_iter().next().map(|p| p.body) {
        Some(mail_parser::PartType::Binary(b)) | Some(mail_parser::PartType::InlineBinary(b)) => b.into_owned(),
        Some(mail_parser::PartType::Text(t)) | Some(mail_parser::PartType::Html(t)) => t.into_owned().into_bytes(),
        Some(mail_parser::PartType::Message(m)) => m.raw_message.into_owned(),
        _ => body.to_vec(),
    }
}

impl MailProvider for ImapProvider {
    fn supports_drafts(&self) -> bool { true }

    fn manages_folders(&self) -> bool { true }

    fn supports_delete_forever(&self) -> bool { true }

    fn create_folder(&self, account: &Account, name: &str, parent: Option<&Label>, labels: &[Label]) -> BoxFuture<'_, Result<Label, ProviderError>> {
        let (account, name, parent, labels) = (account.clone(), name.trim().to_owned(), parent.cloned(), labels.to_vec());
        Box::pin(async move { self.make_folder(&account, &name, parent.as_ref(), &labels) })
    }

    fn rename_folder(&self, account: &Account, label: &Label, name: &str, labels: &[Label]) -> BoxFuture<'_, Result<Vec<RenamedFolder>, ProviderError>> {
        let (account, label, name, labels) = (account.clone(), label.clone(), name.trim().to_owned(), labels.to_vec());
        Box::pin(async move { self.rename_user_folder(&account, &label, &name, &labels) })
    }

    fn move_folder(&self, account: &Account, label: &Label, parent: Option<&Label>, labels: &[Label]) -> BoxFuture<'_, Result<Vec<RenamedFolder>, ProviderError>> {
        let (account, label, parent, labels) = (account.clone(), label.clone(), parent.cloned(), labels.to_vec());
        Box::pin(async move { self.move_user_folder(&account, &label, parent.as_ref(), &labels) })
    }

    fn delete_folder(&self, _account: &Account, label: &Label) -> BoxFuture<'_, Result<(), ProviderError>> {
        let label = label.clone();
        Box::pin(async move { self.delete_user_folder(&label) })
    }

    fn list_drafts(&self, _account: &Account) -> BoxFuture<'_, Result<Vec<RemoteDraft>, ProviderError>> {
        Box::pin(async move { self.draft_listing() })
    }

    fn fetch_draft(&self, _account: &Account, remote: &RemoteDraft) -> BoxFuture<'_, Result<Option<Vec<u8>>, ProviderError>> {
        let remote = remote.clone();
        Box::pin(async move { self.draft_content(&remote) })
    }

    fn put_draft(&self, _account: &Account, remote: Option<&RemoteDraft>, raw: &[u8], message_id: &str, _thread_id: Option<&str>) -> BoxFuture<'_, Result<Option<RemoteDraft>, ProviderError>> {
        let (remote, raw, message_id) = (remote.cloned(), raw.to_vec(), message_id.to_owned());
        Box::pin(async move { self.write_draft(remote.as_ref(), &raw, &message_id) })
    }

    fn delete_remote_draft(&self, _account: &Account, remote: &RemoteDraft) -> BoxFuture<'_, Result<(), ProviderError>> {
        let remote = remote.clone();
        Box::pin(async move { self.remove_draft(&remote) })
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Imap
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            self.with_session(|conn| match conn.session().noop() {
                Ok(()) => Ok(()),
                Err(e) => Err(conn.err(&e)),
            })
        })
    }

    fn fetch_snapshot(&self, account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
        let account = account.clone();
        Box::pin(async move { self.snapshot(&account) })
    }

    fn fetch_changes(&self, account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
        let account = account.clone();
        let checkpoint = checkpoint.to_owned();
        Box::pin(async move { self.changes(&account, &checkpoint, false) })
    }

    fn verify_changes(&self, account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
        let account = account.clone();
        let checkpoint = checkpoint.to_owned();
        Box::pin(async move { self.changes(&account, &checkpoint, true) })
    }

    fn fetch_messages(&self, account: &Account, ids: &[ProviderId], _labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
        let account = account.clone();
        let ids = ids.to_vec();
        Box::pin(async move { self.messages(&account, &ids) })
    }

    fn apply(&self, account: &Account, op: &PendingOperation, messages: &[Message], labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
        let account = account.clone();
        let op = op.clone();
        let messages = messages.to_vec();
        let labels = labels.to_vec();
        Box::pin(async move { self.apply_op(&account, &op, &messages, &labels) })
    }

    fn fetch_raw(&self, _account: &Account, message: &Message) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let message = message.clone();
        Box::pin(async move {
            match self.raw(&message) {
                Ok(bytes) => Ok(bytes),
                Err(ProviderError::Rejected(_)) => Ok(crate::message_to_raw(&message)),
                Err(e) => Err(e),
            }
        })
    }

    fn fetch_original(&self, _account: &Account, message: &Message) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let message = message.clone();
        Box::pin(async move { self.raw(&message) })
    }

    fn fetch_attachment(&self, _account: &Account, message: &Message, attachment: &Attachment) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let message = message.clone();
        let attachment = attachment.clone();
        Box::pin(async move { self.attachment(&message, &attachment) })
    }

    fn mcp_mail_search_folder(&self, folder: &str, query: &str, limit: usize, deadline: std::time::Instant)
        -> BoxFuture<'_, Result<(Vec<ProviderId>, bool), ProviderError>>
    {
        let (folder, query) = (folder.to_owned(), query.to_owned());
        Box::pin(async move { self.mcp_mail_search_in_folder(&folder, &query, limit, deadline) })
    }

    fn search(&self, account: &Account, query: &str, limit: usize) -> BoxFuture<'_, Result<Vec<ProviderId>, ProviderError>> {
        let email = account.email.clone();
        let query = query.to_owned();
        Box::pin(async move { self.search_server(&email, &query, limit) })
    }

    fn send(&self, account: &Account, draft: &Draft, context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
        let account = account.clone();
        let draft = draft.clone();
        Box::pin(async move { self.send_draft(&account, &draft, context) })
    }

    fn reconcile_send(&self, _account: &Account, draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
        let draft = draft.clone();
        Box::pin(async move { self.reconcile(&draft) })
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn provider_ids_round_trip() {
        let id = MessageRef::provider_id("Work/Clients", 1760400000, 42);
        assert_eq!(id.0, "Work/Clients\u{1f}1760400000\u{1f}42");
        assert_eq!(MessageRef::parse(&id), Some(MessageRef { folder: "Work/Clients".into(), uidvalidity: 1760400000, uid: 42 }));
        assert_eq!(MessageRef::parse(&ProviderId("gmail-id".into())), None);
    }

    #[test]
    fn a_folder_is_skipped_only_when_status_shows_nothing_changed() {
        let read = FolderCursor { uidvalidity: 7, uid_next: 10, exists: 4, highest_modseq: 42, ..Default::default() };
        let same = FolderStatus { uidvalidity: 7, uid_next: 10, exists: 4, highest_modseq: Some(42) };
        assert!(folder_unchanged(&read, &same, true, true));
        assert!(!folder_unchanged(&read, &FolderStatus { uid_next: 11, ..same }, true, false), "new mail");
        assert!(!folder_unchanged(&read, &FolderStatus { exists: 3, ..same }, true, false), "a message left");
        assert!(!folder_unchanged(&read, &FolderStatus { highest_modseq: Some(43), ..same }, true, false), "a flag changed");
        assert!(!folder_unchanged(&read, &FolderStatus { uidvalidity: 8, ..same }, true, false), "UIDVALIDITY changed");
        assert!(!folder_unchanged(&FolderCursor { fresh: true, ..read.clone() }, &same, true, false), "never read");
        assert!(!folder_unchanged(&FolderCursor { uid_next: 0, ..read.clone() }, &same, true, false), "state unknown (old checkpoint)");
        // Without CONDSTORE, flags only show by reading: skip unless the flag refresh is due.
        let plain = FolderStatus { highest_modseq: None, ..same };
        let read_plain = FolderCursor { highest_modseq: 0, ..read };
        assert!(folder_unchanged(&read_plain, &plain, false, false));
        assert!(!folder_unchanged(&read_plain, &plain, false, true));
    }

    #[test]
    fn list_status_responses_give_folders_subscriptions_and_state() {
        let data = b"* LIST (\\HasNoChildren \\Subscribed) \"/\" \"INBOX\"\r\n* STATUS \"INBOX\" (MESSAGES 4 UIDNEXT 10 UIDVALIDITY 7 HIGHESTMODSEQ 42)\r\n* LIST (\\Noselect \\HasChildren) \"/\" \"Work\"\r\n* LIST (\\HasNoChildren) \"/\" \"Work/Entw&APw-rfe\"\r\n* STATUS \"Work/Entw&APw-rfe\" (MESSAGES 0 UIDNEXT 1 UIDVALIDITY 9)\r\nA4 OK List completed.\r\n";
        let (folders, statuses) = parse_list_status(data).expect("parsed");
        let summary: Vec<(&str, bool)> = folders.iter().map(|f| (f.path.as_str(), f.subscribed)).collect();
        assert_eq!(summary, vec![("INBOX", true), ("Work", false), ("Work/Entw&APw-rfe", false)]);
        assert!(!folders[1].selectable());
        assert_eq!(statuses["INBOX"], FolderStatus { uidvalidity: 7, uid_next: 10, exists: 4, highest_modseq: Some(42) });
        assert_eq!(statuses["Work/Entw&APw-rfe"], FolderStatus { uidvalidity: 9, uid_next: 1, exists: 0, highest_modseq: None });
        assert!(!statuses.contains_key("Work"), "a \\Noselect folder has no STATUS");
    }

    #[test]
    fn a_list_status_line_that_cannot_be_read_gives_no_list_rather_than_part_of_one() {
        let data = b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (((garbage\r\n* LIST (\\HasNoChildren) \"/\" \"Work\"\r\nA4 OK List completed.\r\n";
        assert!(parse_list_status(data).is_none(), "Work would otherwise look deleted");
    }

    #[test]
    fn checkpoint_round_trips_and_rejects_other_versions() {
        let mut cp = Checkpoint { version: Checkpoint::VERSION, listed_at: 5, cycle: 2, folders: BTreeMap::new() };
        cp.folders.insert("INBOX".into(), FolderCursor { kind: "inbox".into(), uidvalidity: 7, highest_uid: 9, highest_modseq: 42, known: "3:9".into(), seen: "3:5".into(), flagged: "9".into(), delimiter: Some("/".into()), special_use: None, subscribed: true, fresh: false, uid_next: 10, exists: 7 });
        let json = cp.to_json();
        assert_eq!(Checkpoint::parse(&json).unwrap(), cp);
        assert_eq!(Checkpoint::parse("12345"), Err(ProviderError::CheckpointExpired), "a Gmail history id is not ours");
        assert_eq!(Checkpoint::parse(r#"{"version":99}"#), Err(ProviderError::CheckpointExpired));
        let rows = folder_states(&json);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].path.as_str(), rows[0].uidvalidity, rows[0].highest_uid, rows[0].highest_modseq, rows[0].delimiter.as_deref()), ("INBOX", Some(7), 9, Some(42), Some("/")));
        let old: Checkpoint = Checkpoint::parse(r#"{"version":1,"folders":{"INBOX":{"kind":"inbox","uidvalidity":7,"highest_uid":9,"known":"3:9"}}}"#).unwrap();
        assert_eq!(old.folders["INBOX"].highest_modseq, 0, "a checkpoint written before CONDSTORE support still parses");
        assert_eq!((old.folders["INBOX"].uid_next, old.folders["INBOX"].exists), (0, 0), "one written before STATUS skipping reads every folder once");
    }

    #[test]
    fn folder_limits_scale_with_the_inbox_preference() {
        let servers = MailServers { incoming: ServerEndpoint::new("localhost", 143, Security::None, "j"), outgoing: ServerEndpoint::new("localhost", 25, Security::None, "j"), pop3: None, imap: None, oauth: None };
        let p = ImapProvider::new(servers.clone(), "pw");
        assert_eq!((p.folder_limit(LabelKind::Inbox), p.folder_limit(LabelKind::Sent), p.folder_limit(LabelKind::Trash), p.folder_limit(LabelKind::Spam), p.folder_limit(LabelKind::User)), (100, 40, 20, 10, 20));
        let p = ImapProvider::new(servers, "pw").with_inbox_limit(300);
        assert_eq!((p.folder_limit(LabelKind::Inbox), p.folder_limit(LabelKind::Sent), p.folder_limit(LabelKind::Spam)), (300, 120, 30));
        assert!(!format!("{p:?}").contains("pw"), "the password never appears in Debug output");
    }

    #[test]
    fn search_criteria_quote_ascii_and_use_literals_for_the_rest() {
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(search_criteria(&words(&["invoice", "q\"uote"]), false), "TEXT \"invoice\" TEXT \"q\\\"uote\"");
        assert_eq!(search_criteria(&words(&["café"]), true), "CHARSET UTF-8 TEXT {5+}\r\ncafé");
        assert_eq!(search_criteria(&words(&["café", "bill"]), false), "TEXT \"bill\"", "a non-ASCII word is dropped without LITERAL+");
        assert_eq!(search_criteria(&words(&["café"]), false), "");
    }

    #[test]
    fn structured_search_criteria_translates_compound_filters_and_or() {
        let now_ms = overlook_core::tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap();
        let c1 = structured_search_criteria(
            "to:howard.rouse@mortgageautomator.com subject:\"Closing Disclosure\" is:unread -from:me",
            "jason@example.com",
            false,
            now_ms,
        );
        assert_eq!(
            c1,
            "TO \"howard.rouse@mortgageautomator.com\" SUBJECT \"Closing Disclosure\" UNSEEN NOT (FROM \"jason@example.com\")"
        );
        let c2 = structured_search_criteria("is:starred OR larger:1m", "jason@example.com", false, now_ms);
        assert_eq!(c2, "OR (FLAGGED) (LARGER 1048576)");
    }

    #[test]
    fn decodes_parts_by_their_mime_headers() {
        assert_eq!(decode_part(b"Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n", b"JVBERi0xLjQK"), b"%PDF-1.4\n");
        assert_eq!(decode_part(b"Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: binary\r\n", b"\x00\x01\xff"), b"\x00\x01\xff");
        assert_eq!(decode_part(b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n", b"Caf=C3=A9"), "Café".as_bytes());
        assert_eq!(decode_part(b"", b"raw"), b"raw");
    }

    #[test]
    fn vanished_huge_ranges_only_intersect_known_uids() {
        let known: BTreeSet<u32> = [5, 42, 10_000, u32::MAX - 1].into_iter().collect();
        let mut vanished = BTreeSet::new();
        collect_vanished(&[1..=u32::MAX, 500..=100], &known, &mut vanished);
        assert_eq!(vanished, known);

        let mut partial = BTreeSet::new();
        collect_vanished(&[10..=100, 1_000_000..=u32::MAX], &known, &mut partial);
        assert_eq!(partial, [42, u32::MAX - 1].into_iter().collect());
    }

    #[test]
    fn expand_uid_set_caps_adversarial_ranges() {
        let huge = vec![UidSetMember::UidRange(1..=u32::MAX)];
        let expanded = expand_uid_set(&huge);
        assert_eq!(expanded.len(), FETCH_CHUNK);
        assert_eq!(expanded[0], 1);
        assert_eq!(*expanded.last().unwrap(), FETCH_CHUNK as u32);
    }

    #[test]
    fn quote_mailbox_and_search_criteria_strip_crlf_and_control_chars() {
        let quoted = quote_mailbox("INBOX\r\nA999 LOGOUT\0\x07");
        assert!(!quoted.contains('\r') && !quoted.contains('\n') && !quoted.contains('\0'));
        assert_eq!(quoted, "\"INBOXA999 LOGOUT\"");

        let now_ms = overlook_core::tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap();
        for lit in [false, true] {
            let inj = structured_search_criteria(
                "from:\"alice\r\nA999 LOGOUT\0\"",
                "jason@example.com",
                lit,
                now_ms,
            );
            assert!(!inj.contains('\r') && !inj.contains('\n') && !inj.contains('\0'), "{inj:?}");
            assert_eq!(inj, "FROM \"aliceA999 LOGOUT\"");
        }

        // Non-ASCII literal also strips CR/LF/NUL inside the literal payload.
        let non_ascii_inj = structured_search_criteria(
            "from:\"café\r\nA999 LOGOUT\0\"",
            "jason@example.com",
            true,
            now_ms,
        );
        assert_eq!(
            non_ascii_inj,
            "CHARSET UTF-8 FROM {16+}\r\ncaféA999 LOGOUT"
        );

        let plain = search_criteria(&["alice\r\nA999 LOGOUT".into(), "\r\n\0".into()], false);
        assert!(!plain.contains('\r') && !plain.contains('\n') && !plain.contains('\0'));
        assert_eq!(plain, "TEXT \"aliceA999 LOGOUT\"");

        let plain_non_ascii = search_criteria(&["café\r\nA999".into()], true);
        assert_eq!(plain_non_ascii, "CHARSET UTF-8 TEXT {9+}\r\ncaféA999");
    }

    #[test]
    fn structured_search_criteria_pads_dates_fixes_older_than_and_avoids_narrowing_or() {
        use jiff::ToSpan;
        use overlook_core::tz;
        let now_ms = tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap();
        let fmt = |d: jiff::civil::Date| -> String {
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let m = MONTHS[(d.month() as usize).saturating_sub(1).min(11)];
            format!("{:02}-{m}-{:04}", d.day(), d.year())
        };
        let d_2026_12_01 = jiff::civil::date(2026, 12, 1);
        // after:2026-12-01 -> SINCE (Dec 1 - 1d) = SINCE 30-Nov-2026
        assert_eq!(
            structured_search_criteria("after:2026-12-01", "j@e.com", false, now_ms),
            "SINCE 30-Nov-2026"
        );
        // -after:2026-12-01 -> BEFORE (Dec 1 + 1d) = BEFORE 02-Dec-2026
        assert_eq!(
            structured_search_criteria("-after:2026-12-01", "j@e.com", false, now_ms),
            "BEFORE 02-Dec-2026"
        );
        // before:2026-12-01 -> BEFORE 02-Dec-2026
        assert_eq!(
            structured_search_criteria("before:2026-12-01", "j@e.com", false, now_ms),
            "BEFORE 02-Dec-2026"
        );
        // -before:2026-12-01 -> SINCE 30-Nov-2026
        assert_eq!(
            structured_search_criteria("-before:2026-12-01", "j@e.com", false, now_ms),
            "SINCE 30-Nov-2026"
        );
        // on:2026-12-01 -> SINCE 30-Nov-2026 BEFORE 03-Dec-2026
        assert_eq!(
            structured_search_criteria("on:2026-12-01", "j@e.com", false, now_ms),
            "SINCE 30-Nov-2026 BEFORE 03-Dec-2026"
        );
        // -on:2026-12 (month) -> OR (BEFORE 02-Dec-2026) (SINCE 31-Dec-2026)
        assert_eq!(
            structured_search_criteria("-on:2026-12", "j@e.com", false, now_ms),
            "OR (BEFORE 02-Dec-2026) (SINCE 31-Dec-2026)"
        );

        let cutoff_1d = now_ms - 86_400_000;
        let cutoff_date = tz::local_date(cutoff_1d);
        let newer_expected = format!("SINCE {}", fmt(cutoff_date.checked_add((-1_i64).days()).unwrap()));
        // older_than:1d -> cutoff_date + 2d (1d for inclusive cutoff date, 1d for tz skew)
        let older_expected = format!("BEFORE {}", fmt(cutoff_date.checked_add(2_i64.days()).unwrap()));
        assert_eq!(
            structured_search_criteria("newer_than:1d", "j@e.com", false, now_ms),
            newer_expected
        );
        assert_eq!(
            structured_search_criteria("older_than:1d", "j@e.com", false, now_ms),
            older_expected
        );
        assert_eq!(
            structured_search_criteria("-older_than:1d", "j@e.com", false, now_ms),
            newer_expected
        );
        assert_eq!(
            structured_search_criteria("-newer_than:1d", "j@e.com", false, now_ms),
            older_expected
        );
        let _ = d_2026_12_01;

        // Unrepresentable OR branches omit the whole OR query rather than narrowing it.
        assert_eq!(
            structured_search_criteria("from:alice OR has:attachment", "j@e.com", false, now_ms),
            ""
        );
        assert_eq!(
            structured_search_criteria("has:attachment OR is:unread", "j@e.com", false, now_ms),
            ""
        );
        assert_eq!(
            structured_search_criteria("from:alice OR café", "j@e.com", false, now_ms),
            ""
        );
        // Representable branch with an extra AND filter alongside another OR branch still narrows safely.
        assert_eq!(
            structured_search_criteria(
                "from:alice has:attachment OR is:unread",
                "j@e.com",
                false,
                now_ms,
            ),
            "OR (FROM \"alice\") (UNSEEN)"
        );
    }

    #[test]
    fn literal_minus_enforces_rfc7888_4096_byte_cap() {
        let now_ms = overlook_core::tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap();
        let exact_4096 = format!("é{}", "a".repeat(4094));
        assert_eq!(exact_4096.len(), 4096);
        let over_4096 = format!("é{}", "a".repeat(4095));
        assert_eq!(over_4096.len(), 4097);

        // LITERAL- (4096 cap) allows 4096 bytes and omits >4096 bytes.
        let ok = search_criteria_with_limit(&[exact_4096.clone()], Some(RFC7888_LITERAL_MINUS_MAX_BYTES));
        assert!(ok.starts_with("CHARSET UTF-8 TEXT {4096+}\r\n"));

        let dropped = search_criteria_with_limit(&[over_4096.clone()], Some(RFC7888_LITERAL_MINUS_MAX_BYTES));
        assert_eq!(dropped, "");

        let query_ok = format!("subject:\"{exact_4096}\"");
        assert!(structured_search_criteria_with_limit(
            &query_ok,
            "j@e.com",
            Some(RFC7888_LITERAL_MINUS_MAX_BYTES),
            now_ms,
        )
        .contains("{4096+}"));

        let query_over = format!("subject:\"{over_4096}\"");
        assert_eq!(
            structured_search_criteria_with_limit(
                &query_over,
                "j@e.com",
                Some(RFC7888_LITERAL_MINUS_MAX_BYTES),
                now_ms,
            ),
            ""
        );

        // LITERAL+ (unlimited) allows >4096 bytes.
        assert!(structured_search_criteria_with_limit(&query_over, "j@e.com", Some(usize::MAX), now_ms).contains("{4097+}"));
    }

    fn run_fut<T>(f: BoxFuture<'_, T>) -> T {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        fn noop(_: *const ()) {}
        fn clone(p: *const ()) -> RawWaker {
            RawWaker::new(p, &VTABLE)
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut f = f;
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn incremental_sync_never_drops_burst_exceeding_folder_limit() {
        use super::fake::{serve, FakeFolder, FakeMessage, FakeState};

        let make_msg = |uid_label: usize| -> FakeMessage {
            let raw = format!(
                "From: sender@example.com\r\nTo: jason@example.com\r\nSubject: Msg {uid_label}\r\nDate: Thu, 15 Oct 2026 08:00:00 +0000\r\nMessage-ID: <msg-{uid_label}@example.com>\r\n\r\nbody {uid_label}\r\n"
            )
            .into_bytes();
            FakeMessage::new(&[], "15-Oct-2026 08:00:00 +0000", raw)
        };

        for use_qresync in [false, true] {
            let mut state = FakeState::default();
            if use_qresync {
                state.capabilities = "IMAP4rev1 UIDPLUS MOVE IDLE SPECIAL-USE LITERAL+ ENABLE CONDSTORE QRESYNC LIST-STATUS".into();
            }
            let mut inbox = FakeFolder::new("INBOX", &["\\HasNoChildren"], 1760400000);
            for i in 1..=5 {
                inbox.add(make_msg(i));
            }
            state.folders = vec![inbox];
            state.subscribed = ["INBOX"].into_iter().map(str::to_owned).collect();

            let server = serve(state);
            let servers = MailServers {
                incoming: ServerEndpoint::new("127.0.0.1", server.addr.port(), Security::None, "jason@example.com"),
                outgoing: ServerEndpoint::new("127.0.0.1", 1, Security::None, "jason@example.com"),
                pop3: None,
                imap: None,
                oauth: None,
            };
            let p = ImapProvider::new(servers, "hunter2")
                .with_timeout(Duration::from_secs(5))
                .with_inbox_limit(20);
            let acct = Account {
                id: AccountId::from("imap:jason@example.com"),
                provider: ProviderKind::Imap,
                display_name: "Jason".into(),
                email: "jason@example.com".into(),
                created_at: 0,
            };

            let snap = run_fut(p.fetch_snapshot(&acct)).unwrap();
            assert_eq!(snap.message_ids.len(), 5);
            let mut cp = snap.checkpoint.unwrap();

            // Add 250 new UIDs (6..=255), exceeding the per-cycle cap (200).
            {
                let mut s = server.state.lock().unwrap();
                let inbox = s.folder_mut("INBOX");
                for i in 6..=255 {
                    inbox.add(make_msg(i));
                }
            }

            let mut synced_uids: BTreeSet<u32> = BTreeSet::new();
            let c1 = run_fut(p.fetch_changes(&acct, &cp)).unwrap();
            assert_eq!(c1.message_ids.len(), 200);
            for id in &c1.message_ids {
                synced_uids.insert(MessageRef::parse(id).unwrap().uid);
            }
            cp = c1.checkpoint.unwrap();
            let cp1 = Checkpoint::parse(&cp).unwrap();
            assert_eq!(cp1.folders["INBOX"].highest_uid, 205);
            assert_eq!(cp1.folders["INBOX"].uid_next, 0, "uid_next stays 0 until catch-up finishes");

            // Cycle 2 catches up the remaining 50 UIDs (206..=255).
            let c2 = run_fut(p.fetch_changes(&acct, &cp)).unwrap();
            assert_eq!(c2.message_ids.len(), 50);
            for id in &c2.message_ids {
                synced_uids.insert(MessageRef::parse(id).unwrap().uid);
            }
            cp = c2.checkpoint.unwrap();
            let cp2 = Checkpoint::parse(&cp).unwrap();
            assert_eq!(cp2.folders["INBOX"].highest_uid, 255);
            assert_eq!(cp2.folders["INBOX"].uid_next, 256);

            let expected: BTreeSet<u32> = (6..=255).collect();
            assert_eq!(synced_uids, expected, "every UID 6..=255 synced (qresync={use_qresync})");

            // Quiet cycle produces no new mail, and verify_changes sees zero untracked messages.
            let quiet = run_fut(p.fetch_changes(&acct, &cp)).unwrap();
            assert!(quiet.message_ids.is_empty() && quiet.upserts.is_empty());
            let verified = run_fut(p.verify_changes(&acct, quiet.checkpoint.as_deref().unwrap())).unwrap();
            assert!(verified.untracked.is_empty(), "{:?}", verified.untracked);
            assert_eq!(verified.complete.unwrap().len(), 255);
        }
    }

    #[test]
    fn search_server_includes_trash_and_spam_when_targeted_and_respects_literal_minus_cap() {
        use super::fake::{serve, FakeFolder, FakeMessage, FakeState};

        let make_msg = |subject: &str, body: &str| -> FakeMessage {
            let raw = format!(
                "From: x@example.com\r\nTo: jason@example.com\r\nSubject: {subject}\r\nDate: Thu, 15 Oct 2026 08:00:00 +0000\r\nMessage-ID: <{subject}@example.com>\r\n\r\n{body}\r\n"
            )
            .into_bytes();
            FakeMessage::new(&[], "15-Oct-2026 08:00:00 +0000", raw)
        };

        let mut state = FakeState::default();
        state.capabilities = "IMAP4rev1 UIDPLUS MOVE IDLE SPECIAL-USE LITERAL- ENABLE".into();
        let mut inbox = FakeFolder::new("INBOX", &["\\HasNoChildren"], 1760400000);
        inbox.add(make_msg("inbox-contract", "contract in inbox"));
        let mut trash = FakeFolder::new("Trash", &["\\HasNoChildren", "\\Trash"], 1760400003);
        trash.add(make_msg("trash-contract", "contract in trash"));
        let mut spam = FakeFolder::new("Spam", &["\\HasNoChildren", "\\Junk"], 1760400004);
        spam.add(make_msg("spam-contract", "contract in spam"));
        state.folders = vec![inbox, trash, spam];
        state.subscribed = ["INBOX", "Trash", "Spam"].into_iter().map(str::to_owned).collect();

        let server = serve(state);
        let servers = MailServers {
            incoming: ServerEndpoint::new("127.0.0.1", server.addr.port(), Security::None, "jason@example.com"),
            outgoing: ServerEndpoint::new("127.0.0.1", 1, Security::None, "jason@example.com"),
            pop3: None,
            imap: None,
            oauth: None,
        };
        let p = ImapProvider::new(servers, "hunter2").with_timeout(Duration::from_secs(5));
        let acct = Account {
            id: AccountId::from("imap:jason@example.com"),
            provider: ProviderKind::Imap,
            display_name: "Jason".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };

        // Default query skips Trash & Spam.
        assert_eq!(
            run_fut(p.search(&acct, "contract", 20)).unwrap(),
            vec![MessageRef::provider_id("INBOX", 1760400000, 1)]
        );
        // in:trash searches Trash.
        assert_eq!(
            run_fut(p.search(&acct, "in:trash contract", 20)).unwrap(),
            vec![MessageRef::provider_id("Trash", 1760400003, 1)]
        );
        // in:spam searches Spam.
        assert_eq!(
            run_fut(p.search(&acct, "in:spam contract", 20)).unwrap(),
            vec![MessageRef::provider_id("Spam", 1760400004, 1)]
        );
        // in:anywhere searches all three.
        let anywhere = run_fut(p.search(&acct, "in:anywhere contract", 20)).unwrap();
        assert_eq!(anywhere.len(), 3);

        // Server only advertised LITERAL-: verify capabilities and >4096-byte non-ASCII search doesn't emit {n+}.
        let caps = p.capabilities();
        assert!(caps.literal_plus && caps.literal_minus_only);
        assert_eq!(caps.non_sync_literal_limit(), Some(4096));
        let huge_non_ascii = format!("é{}", "a".repeat(4100));
        let mark = server.state.lock().unwrap().log.len();
        assert!(run_fut(p.search(&acct, &huge_non_ascii, 20)).unwrap().is_empty());
        assert!(
            !server.state.lock().unwrap().log[mark..]
                .iter()
                .any(|l| l.contains("UID SEARCH")),
            "oversized non-ASCII literal must not be sent under LITERAL-"
        );
    }
}
