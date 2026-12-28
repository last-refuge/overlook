//! The main mail window: header, sidebar, message list, reader, composer, status bar.

mod account_mark;
mod account_setup;
mod calendar;
mod calendar_setup;
mod calendar_subscription;
mod calendar_changes;
mod composer;
mod composer_window;
pub(crate) mod context_menu;
mod email_modal;
mod folder_manage;
mod folder_window;
mod history;
mod contact_card;
mod contacts;
mod contacts_setup;
mod mail_highlight;
mod offline;
mod palette;
mod prompt;
mod list;
mod list_menu;
#[cfg(target_os = "macos")]
mod macos_menu;
mod search;
mod settings;
mod shortcuts;
mod signature;
mod reader;
mod reminders;
mod sidebar;
mod shell;
mod snooze;
mod toolbar;
mod widgets;
mod time_zone;
mod welcome;

use overlook_provider::gmail::api::SessionExpiry;
use crate::assets::icon;
use crate::google_signin::{self, PendingSignIn, SignInResult};
use crate::updater::{self, InstallKind, PacmanOutcome, Progress, ReleaseInfo};
use crate::{credentials, providers};
use crate::sync::{run_sync, SyncOutcome};
use crate::theme::{self, ActivePalette, Palette};
use crate::SETTING_APPEARANCE;
pub use account_setup::{AccountSetup, SetupMode};
pub use calendar::{CalView, Module, NewEvent};
pub use composer::Composer;
pub(crate) use composer_window::{WeakWindowOwner, WindowSetup};
pub(crate) use reminders::ReminderWindow;
pub use settings::{SettingsPage, SettingsState};
pub(crate) use shortcuts::{apply_keybindings as apply_shortcuts, current_shortcuts, KeyboardSettingsState};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    h_resizable, resizable_panel, v_resizable, ResizableState, Sizable, TitleBar, WindowExt,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use gpui_kit::base::{h_flex, v_flex};
use overlook_core::time::{format_clock, now, Timestamp};
use overlook_core::*;
use overlook_provider::sample::SampleProvider;
use overlook_store::{LocalChange, ListFilter, MailIndex, MailboxView, Store};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use widgets::*;

actions!(
    overlook,
    [
        Compose,
        FocusSearch,
        OpenCommandPalette,
        Escape,
        SendMessage,
        Reply,
        ReplyAll,
        Forward,
        NextConversation,
        PrevConversation,
        SwitchToMail,
        SwitchToCalendar,
        SwitchToContacts,
        ToggleSidebar,
        CalendarPrevious,
        CalendarNext,
        CalendarToday,
        CalendarDay,
        CalendarWeek,
        CalendarAgenda,
        CalendarMonth,
        NewEventAction,
        SaveCalendarEvent,
        OpenSettings,
        QuitOverlook,
        ArchiveSelected,
        TrashSelected,
        ToggleStar,
        ToggleRead,
        OpenSelected,
        SyncNow,
        CalendarDeleteSelected,
        CalendarEditSelected,
        CalendarSelectNext,
        CalendarSelectPrevious,
        FormatBold,
        FormatItalic,
        FormatStrike,
        FormatCode,
        FormatBullets,
        FormatNumbers,
        FormatQuote,
        TogglePreview,
        ToggleMessageHistory,
        PopOutComposer,
        FocusSettingsSearch,
        RenameFolder,
        UndoLast,
        ShowHistory,
        ExtendSelectionNext,
        ExtendSelectionPrev,
        SelectAllConversations,
        DeleteForeverSelected,
        MoveSelected,
        SnoozeSelected,
        UnsnoozeSelected,
    ]
);

const WINDOW_CONTEXT: &str = "MailWindow";
/// How many destinations the Move picker's Recent group keeps.
const RECENT_MOVES: usize = 5;
const LIST_CONTEXT: &str = "MessageList";
const CALENDAR_CONTEXT: &str = "CalendarView";
const SETTINGS_CONTEXT: &str = "SettingsDialog";

/// Incoming, unread Inbox messages in `next` that `previous` did not have, newest first,
/// filtered by the new-mail preference (Focused only follows the Focused Inbox split).
pub(crate) fn new_inbox_mail(
    previous: &MailIndex,
    next: &MailIndex,
    owner: &str,
    pref: NewMailNotifications,
    focused_enabled: bool,
    since: i64,
) -> Vec<Message> {
    if pref == NewMailNotifications::Off {
        return Vec::new();
    }
    let inbox = MailboxView::Kind(LabelKind::Inbox);
    let focus = (pref == NewMailNotifications::FocusedOnly && focused_enabled).then_some(FocusTab::Focused);
    let mut out: Vec<Message> = next
        .conversations(owner, &inbox, ListFilter::Unread, focus)
        .iter()
        .flat_map(|c| next.message_ids_in(&c.id))
        .filter(|id| previous.message(id).is_none())
        .filter_map(|id| next.message(&id).cloned())
        .filter(|m| !m.is_read && !m.is_outgoing && m.date >= since)
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.date));
    out
}

/// "1 message", "340 messages".
fn messages_phrase(n: usize) -> String {
    if n == 1 { "1 message".to_owned() } else { format!("{n} messages") }
}

/// Shows an in-app toast and, when the Omarchy option is on, the same message as a
/// desktop notification. Plain information stays in the app.
pub(crate) fn toast(window: &mut Window, cx: &mut App, level: crate::notify::Level, text: impl Into<SharedString>) {
    use crate::notify::Level;
    let text: SharedString = text.into();
    crate::notify::mirror(level, &text);
    let note = match level {
        Level::Success => Notification::success(text),
        Level::Warning => Notification::warning(text),
        Level::Error => Notification::error(text),
        Level::Info | Level::Mail | Level::Reminder => Notification::info(text),
    };
    window.push_notification(note, cx);
}

/// Stored appearance preference, readable from window-level observers.
pub struct AppearanceGlobal(pub AppearancePreference);
impl Global for AppearanceGlobal {}

pub fn init(shortcuts: &ShortcutPrefs, cx: &mut App) {
    prompt::init(cx);
    shortcuts::apply_keybindings(shortcuts, cx);
    #[cfg(target_os = "macos")]
    macos_menu::init(cx);
}

pub struct Nav {
    pub label: SharedString,
    pub icon: &'static str,
    pub view: MailboxView,
    pub color: Option<Hsla>,
    /// How many levels in the folder tree this row sits (0: top level).
    pub depth: usize,
    /// A disclosure arrow for the folders under this row: the `collapsed_sections` key that
    /// remembers it, and whether they are hidden.
    pub expander: Option<(String, bool)>,
    /// An IMAP container (`\Noselect`): it holds folders, not mail, so a click expands or
    /// collapses it instead of opening it, and nothing can be dropped in it but folders.
    pub container: bool,
    /// Shown on hover: where an offline folder is on disk.
    pub tooltip: Option<SharedString>,
}

impl Nav {
    pub fn view(label: &str, icon: &'static str, view: MailboxView) -> Self {
        Self { label: label.to_owned().into(), icon, view, color: None, depth: 0, expander: None, container: false, tooltip: None }
    }
}

pub enum AfterDownload {
    Open,
    SaveTo(PathBuf),
    /// An inline image: the reader picks it up on the next render.
    Inline,
    /// Show the image in the quick look overlay.
    QuickLook,
}

/// What the quick look overlay shows: one image, or the rendered pages of a PDF.
#[derive(Clone, Debug)]
pub struct QuickLook {
    pub attachment: Attachment,
    pub pages: Vec<PathBuf>,
    pub rendering: bool,
    pub error: Option<String>,
}

/// A local write the window already shows but the store may not have yet.
#[derive(Clone)]
enum LocalWrite {
    Change(LocalChange),
    MoveFocus { ids: Vec<MessageId>, focused: bool, sender: Option<String> },
    Snooze { conversation_id: ConversationId, wake_at: Timestamp },
    CancelSnooze { conversation_id: ConversationId },
}

/// The server-side part of a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnlineSearch {
    Idle,
    Searching,
    Done { added: usize },
    Offline,
    Failed(String),
}

/// Uniquely identifies a conversation or single message row together with its owning account,
/// so rows stay distinct in combined and ungrouped views.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ConversationRef {
    pub account_id: AccountId,
    pub id: ConversationId,
    /// Set when conversation grouping is off so individual messages in the same thread
    /// have distinct row identities and single-message reader/action behavior.
    pub message_id: Option<MessageId>,
}

impl ConversationRef {
    #[cfg(test)]
    pub(crate) fn of(summary: &ConversationSummary) -> Self {
        Self::for_summary(summary, true)
    }

    pub(crate) fn for_summary(summary: &ConversationSummary, grouped: bool) -> Self {
        Self {
            account_id: summary.account_id.clone(),
            id: summary.id.clone(),
            message_id: (!grouped).then(|| summary.latest_message_id.clone()),
        }
    }

    /// Unique GPUI element key segment for list rows and per-row controls.
    pub(crate) fn element_key(&self) -> String {
        match &self.message_id {
            Some(mid) => format!("{}-{}", self.account_id.0, mid.0),
            None => format!("{}-{}", self.account_id.0, self.id.0),
        }
    }
}

/// Formats an account entry for the header and sidebar account switcher menus,
/// showing both the account's name and email address when a distinct name exists.
pub(crate) fn format_account_menu_label(custom_name: Option<&str>, display_name: &str, email: &str, kind_label: &str) -> String {
    let name = custom_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .or_else(|| {
            let d = display_name.trim();
            (!d.is_empty()).then_some(d)
        });
    match name {
        Some(n) if !n.eq_ignore_ascii_case(email) => format!("{n} · {email}"),
        _ => format!("{email} · {kind_label}"),
    }
}

/// Combines inbox conversation lists from multiple accounts into a single newest-first list,
/// keeping every conversation attached to its owning account without merging across accounts.
pub(crate) fn combine_inbox_conversations(per_account: impl IntoIterator<Item = Vec<ConversationSummary>>) -> Vec<ConversationSummary> {
    let mut combined: Vec<ConversationSummary> = per_account.into_iter().flatten().collect();
    combined.sort_by(|a, b| {
        b.latest
            .cmp(&a.latest)
            .then_with(|| a.account_id.cmp(&b.account_id))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.latest_message_id.cmp(&b.latest_message_id))
    });
    combined
}

/// The mail a drag carries. A row in the list names its conversation and leaves the
/// messages to be looked up when the drag lands; building their ids for every row on every
/// repaint cost far more than the rare drag that needs them.
#[derive(Clone, Debug)]
pub enum DraggedMail {
    Conversation(ConversationRef),
    /// The selected rows, looked up when the drag lands.
    Selection,
}

/// The sidebar badges of one account, from its index. Every window and every account uses
/// this, so the same mailbox shows the same numbers wherever it appears.
pub(crate) fn sidebar_counts(index: &MailIndex, owner: &str, focused_enabled: bool, grouped: bool) -> HashMap<MailboxView, usize> {
    let mut counts = HashMap::new();
    for view in [MailboxView::Kind(LabelKind::Inbox), MailboxView::Kind(LabelKind::Starred), MailboxView::Kind(LabelKind::Snoozed)]
        .into_iter()
        .chain(index.labels().iter().filter(|l| l.kind == LabelKind::User).map(|l| MailboxView::Label(l.id.clone())))
    {
        let focus = if view == MailboxView::Kind(LabelKind::Inbox) && focused_enabled { Some(FocusTab::Focused) } else { None };
        let n = index.view_count_mode(owner, &view, focus, grouped);
        counts.insert(view, n);
    }
    counts
}

/// An account header being dragged to a new place in the sidebar.
#[derive(Clone, Debug)]
pub struct AccountDrag {
    pub account: AccountId,
    pub name: String,
}

/// A Favorites row being dragged to a new place in Favorites.
#[derive(Clone, Debug)]
pub struct FavoriteDrag {
    pub favorite: Favorite,
    pub name: String,
}

/// One of the account's own folders being dragged onto another folder, the Inbox or the
/// account (top level).
#[derive(Clone, Debug)]
pub struct FolderDrag {
    pub account: AccountId,
    pub label: Label,
}

impl FolderDrag {
    /// Whether dropping on `target` (`None`: the account's top level) of `account` is a move.
    pub fn fits(&self, account: &AccountId, target: Option<&Label>) -> bool {
        &self.account == account && target.is_none_or(|t| t.id != self.label.id) && overlook_core::sidebar::can_move_folder(&self.label.name, target.map(|t| t.name.as_str()))
    }
}

/// A conversation being dragged from the list onto the sidebar.
#[derive(Clone, Debug)]
pub struct ConversationDrag {
    pub mail: DraggedMail,
    pub title: String,
    pub count: usize,
}

/// The small card that follows the pointer during a drag.
pub struct DragPreview {
    pub label: String,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        h_flex()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(7.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.accent)
            .shadow_md()
            .text_size(crate::ui::ui_px(13.))
            .text_color(p.foreground)
            .child(icon("mail").size(px(14.)).text_color(p.accent))
            .child(self.label.clone())
    }
}

#[derive(Clone, PartialEq)]
pub enum ListRow {
    Group(SharedString, usize),
    Conversation(ConversationSummary),
    Draft(Draft),
}

/// What the list's rows were last built from. Building them copies every conversation, so
/// that waits for one of these to change instead of repeating on every repaint.
#[derive(Clone, PartialEq)]
struct RowsKey {
    /// Bumped whenever the conversations, drafts or Outbox are reloaded.
    data: u64,
    account: AccountId,
    all_inboxes: bool,
    view: MailboxView,
    filter: ListFilter,
    inbox_tab: Option<FocusTab>,
    searching: bool,
    grouped: bool,
    /// Today, because the day groups ("Today", "Yesterday") move at midnight.
    today: i64,
    time_zone_revision: u64,
}

/// The settings that decide how tall a row is.
#[derive(Clone, PartialEq, Eq)]
struct RowLayout {
    compact: bool,
    avatars: bool,
    previews: bool,
    all_inboxes: bool,
    ui_size: u8,
    list_family: String,
    list_size: Option<u8>,
}

/// Converts a baseline UI text size (designed at the default 14 px root) into `rems`
/// so all application chrome scales smoothly with the user's Interface text size setting.
pub(crate) fn ui_px(px_at_default: f32) -> Rems {
    rems(px_at_default / f32::from(FontPrefs::DEFAULT_UI_SIZE))
}

/// Hands a received attachment to the desktop, except programs and scripts: those are
/// never launched from Overlook (saving them is still possible). Downloaded files are
/// written without the executable bit.
pub(super) fn open_received_attachment(path: &std::path::Path, filename: &str, window: &mut Window, cx: &mut App) {
    use overlook_core::attachment_policy::{blocked_extension, is_executable_content};
    let head = std::fs::File::open(path).and_then(|mut f| { use std::io::Read; let mut buf = vec![0; 512]; let n = f.read(&mut buf)?; buf.truncate(n); Ok(buf) }).unwrap_or_default();
    if blocked_extension(filename).is_some() || is_executable_content(&head) {
        tracing::info!(target: "overlook::attachments", "refused to open a received program or script");
        crate::ui::toast(window, cx, crate::notify::Level::Warning, "This attachment is a program or script, so Overlook won’t open it. Use Save as… only if you trust the sender.");
        return;
    }
    cx.open_with_system(path);
}

const SIGNED_OUT_WORDING: &str = "You signed out of this account. Sign in again to continue syncing. Downloaded mail stays on this device.";
const SESSION_IDLE_WORDING: &str = "Signed out after 90 days without use. Sign in again to continue syncing.";
const SESSION_AGE_WORDING: &str = "Signed out because this sign-in is 180 days old. Sign in again to continue syncing.";

/// Ends an account's session everywhere it exists: revokes the Google grant (through the
/// shared client, so cloned providers stop too), ends a Microsoft session (Microsoft offers
/// no revocation of a single sign-in, so its tokens are only forgotten here), and deletes
/// every stored credential. Shared by Sign out and Remove account. Blocking; run in the
/// background.
fn end_session(account: &Account, id: &AccountId, gmail: Option<Arc<overlook_provider::gmail::GmailClient>>, microsoft: Option<Arc<overlook_provider::microsoft::MicrosoftSession>>) -> Result<(), String> {
    // No session of the account may write its sign-in back once it is deleted below, nor a
    // renewal of its contacts sign-in.
    providers::end_microsoft_sign_ins(id);
    crate::graph_contacts_sync::end_sign_in(id);
    if let Some(session) = microsoft {
        session.disconnect();
    }
    if account.provider == ProviderKind::Gmail {
        if let Some(client) = gmail {
            client.disconnect().map_err(|e| e.to_string())?;
        } else if let Some(tokens) = credentials::load_tokens(id).map_err(|e| e.to_string())? {
            overlook_provider::gmail::oauth::revoke(&tokens).map_err(|e| e.to_string())?;
        }
    }
    if account.provider != ProviderKind::Sample {
        credentials::delete_all_secrets(id).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Stands in for the active account while the device has none. Only the "Add an account"
/// screen renders then (see [`MailWindow::has_account`]), so no mail is read or written
/// under this id.
fn no_account() -> Account {
    Account { id: AccountId::from(""), provider: ProviderKind::Sample, display_name: String::new(), email: String::new(), created_at: 0 }
}

/// "Sign in again" for Google and Microsoft accounts, "Update password" for password
/// accounts. `oauth` says whether an IMAP or POP3 account signs in through an OAuth issuer.
pub(crate) fn sign_in_label_for(provider: ProviderKind, oauth: bool) -> &'static str {
    match provider {
        ProviderKind::Imap | ProviderKind::Pop3 if !oauth => "Update password",
        _ => "Sign in again",
    }
}

/// A browser sign-in in progress (the browser has been opened).
pub struct SignIn {
    cancel: Arc<AtomicBool>,
    /// The address this sign-in was started for ("Sign in again"), if any.
    expected: Option<String>,
    /// Who the browser is signing in to: "Google" or "Microsoft".
    issuer: &'static str,
}

/// The warning shown when Google returns a different account than the one being signed in
/// again: the sign-in still counts for the account actually chosen, but the original stays
/// signed out.
fn sign_in_mismatch(expected: Option<&str>, actual: &str, added: bool) -> Option<String> {
    let expected = expected?.trim().to_lowercase();
    if expected.is_empty() || expected == actual {
        return None;
    }
    Some(if added {
        format!("You signed in as {actual}, not {expected}, so {actual} was added. {expected} still needs you to sign in again.")
    } else {
        format!("You signed in as {actual}, not {expected}. {expected} still needs you to sign in again.")
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    Downloading,
    /// The new version is in place; restart to run it.
    ReadyToRestart,
    /// A terminal window is finishing the pacman step.
    TerminalOpened,
    Failed(String),
}

pub struct UpdateState {
    pub install: InstallKind,
    pub latest: Option<ReleaseInfo>,
    pub phase: UpdatePhase,
    pub progress: Option<Arc<Progress>>,
    pub last_check: i64,
    pub last_result: Option<String>,
    pub dismissed: Option<String>,
}

/// Runs a blocking synchronous job on a dedicated OS thread so GPUI's fixed
/// background executor pool stays free for UI-latency work (tile decoding,
/// draft autosaves, index rebuilds).
pub(super) async fn spawn_blocking_io<T, F>(f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("overlook-io".into())
        .spawn(move || {
            let result = f();
            let _ = tx.send(result);
        });
    if let Err(e) = spawned {
        tracing::warn!("could not spawn blocking io thread: {e}");
        return None;
    }
    rx.await.ok()
}

/// Drives `fut` to completion on the current OS thread without entering a Tokio runtime
/// context, so blocking keyring/credential helpers that call their own `Runtime::block_on`
/// never panic with "Cannot start a runtime from within a runtime".
fn block_on_thread<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Condvar;
    use std::task::{Context, Poll, Wake, Waker};

    struct Signal {
        ready: Mutex<bool>,
        cv: Condvar,
    }
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            *ready = true;
            self.cv.notify_one();
        }
    }

    let signal = Arc::new(Signal {
        ready: Mutex::new(false),
        cv: Condvar::new(),
    });
    let waker = Waker::from(signal.clone());
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        let mut ready = signal.ready.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready {
            ready = signal.cv.wait(ready).unwrap_or_else(|e| e.into_inner());
        }
        *ready = false;
    }
}

/// Runs an async job that performs blocking network/disk/SQLite I/O on a
/// dedicated OS thread instead of GPUI's background executor pool.
pub(super) async fn spawn_blocking_async<T, Fut>(fut: Fut) -> Option<T>
where
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    spawn_blocking_io(move || block_on_thread(fut)).await
}

/// Writes `bytes` to `dest` via a temporary file in `dir` followed by an atomic rename.
pub(super) fn write_file_atomic(dir: &std::path::Path, dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    tmp.persist(dest).map(|_| ()).map_err(|e| e.error)
}

/// Prunes old unencrypted source/print temporary copies on startup.
fn prune_temp_cache_dirs() {
    const MAX_AGE: Duration = Duration::from_secs(24 * 3600);
    const MAX_FILES: usize = 32;
    let now_sys = std::time::SystemTime::now();
    for subdir in ["source", "print"] {
        let dir = crate::updater::cache_dir().join(subdir);
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut kept: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let expired = now_sys.duration_since(modified).is_ok_and(|age| age > MAX_AGE);
            if expired {
                let _ = std::fs::remove_file(&path);
            } else {
                kept.push((modified, path));
            }
        }
        if kept.len() > MAX_FILES {
            kept.sort_by_key(|(t, _)| *t);
            let drop_count = kept.len() - MAX_FILES;
            for (_, path) in kept.into_iter().take(drop_count) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

const MAX_OTHER_INDEXES: usize = 4;
const MAX_PDF_THUMBS: usize = 128;
const MAX_REMOTE_ALLOWED: usize = 512;

/// Set once the first main window has opened; a later one is the window coming back.
static MAIN_WINDOW_OPENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether each module's left navigation sidebar is collapsed; persisted independently per module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct SidebarCollapsed {
    pub mail: bool,
    pub calendar: bool,
    pub contacts: bool,
}

impl SidebarCollapsed {
    pub(super) fn is_collapsed(self, module: Module) -> bool {
        match module {
            Module::Mail => self.mail,
            Module::Calendar => self.calendar,
            Module::Contacts => self.contacts,
        }
    }

    pub(super) fn toggle(&mut self, module: Module) -> bool {
        let slot = match module {
            Module::Mail => &mut self.mail,
            Module::Calendar => &mut self.calendar,
            Module::Contacts => &mut self.contacts,
        };
        *slot = !*slot;
        *slot
    }
}

pub struct MailWindow {
    focus_handle: FocusHandle,
    list_focus: FocusHandle,
    store: Arc<Store>,
    sample: SampleProvider,
    accounts: Vec<Account>,
    providers: HashMap<AccountId, providers::AccountProviders>,
    /// Accounts whose startup keyring/provider initialization is still running off the UI thread.
    providers_loading: HashSet<AccountId>,
    /// Monotonic generation per account, bumped on sign-out, re-sign-in, removal, or provider replacement.
    provider_generation: HashMap<AccountId, u64>,
    /// Cached per-account server settings (refreshed on account/server changes, never read from SQLite in render).
    account_servers: HashMap<AccountId, Option<MailServers>>,
    /// Why an account has no provider (shown as “Sign-in required”).
    provider_issues: HashMap<AccountId, String>,
    removing_accounts: HashSet<AccountId>,
    /// The `IDLE` thread per IMAP account (see `overlook_provider::imap::idle`); each one
    /// reports Inbox changes through `idle_events`, which `watch_idle_events` turns into a
    /// sync of that account. Rebuilt by `refresh_idle_watchers` whenever `providers` change.
    idle_watchers: HashMap<AccountId, overlook_provider::imap::idle::IdleWatcher>,
    idle_events: tokio::sync::mpsc::UnboundedSender<AccountId>,
    signin: Option<SignIn>,
    /// The account whose mail the window shows. Opening an offline folder makes it the
    /// offline account (see `offline.rs`).
    account: Account,
    /// The account that holds offline folders. Not in `accounts`: it has no server, is
    /// never synchronized, and is never what mail is written from.
    offline: Account,
    /// The mail account shown before an offline folder was opened: new messages and replies
    /// are written from it, and Calendar and Contacts show it.
    last_mail_account: Option<AccountId>,
    /// Messages being copied into offline folders right now, so a second drag of the same
    /// mail does not copy it twice.
    offline_moving: HashSet<MessageId>,
    /// Files of offline messages being deleted, removed from disk once the deletion is
    /// written.
    offline_doomed: Vec<PathBuf>,
    /// How many messages offline folders hold while no mail account is connected, for the
    /// add-account page to say they are still here.
    offline_kept: usize,
    time_zone: overlook_core::tz::TimeZone,
    time_zone_revision: u64,
    time_zone_pending: bool,
    time_zone_prompt: Option<overlook_core::tz::DetectedZone>,
    outgoing_dir: PathBuf,

    view: MailboxView,
    /// Showing the combined All Inboxes view across connected mail accounts.
    all_inboxes: bool,
    filter: ListFilter,
    /// The selected conversation that was automatically marked read in the Unread list.
    unread_selection: Option<ConversationRef>,
    search_input: Entity<InputState>,
    search_query: String,
    search_autocomplete: search::SearchAutocompleteState,
    search_coverage: String,
    /// Cached local search coverage sentence for the active query.
    local_search_coverage: String,
    /// Local FTS search hits computed off the UI thread, keyed by `search_generation` and account.
    local_search_hits: Option<(u64, HashMap<AccountId, BTreeSet<MessageId>>)>,
    /// The server-side half of a search: bumped per query so stale results are dropped.
    search_generation: u64,
    online_search: OnlineSearch,

    labels: Vec<Label>,
    conversations: Vec<ConversationSummary>,
    counts: HashMap<MailboxView, usize>,
    /// Cached message count for the active account, updated on reload/index refresh.
    account_message_count: usize,
    /// Headers of every message of the current account, for building the list and the
    /// counts without the database. A local change lands here first so the list updates
    /// at once; the store write and a fresh copy follow on a background thread.
    mail_index: MailIndex,
    mail_index_account: Option<AccountId>,
    /// Indexes of the other accounts, so switching back shows them at once (bounded LRU).
    other_indexes: HashMap<AccountId, MailIndex>,
    other_indexes_lru: VecDeque<AccountId>,
    /// Bumped whenever the index changes; a background rebuild started earlier is dropped.
    mail_index_generation: u64,
    /// Local changes waiting to be written, in order, and the batch being written now.
    /// Shared with the in-flight writer task so changes queued right before a detached
    /// window closes are still flushed in order rather than dropped.
    local_writes: Arc<Mutex<VecDeque<(AccountId, LocalWrite)>>>,
    local_in_flight: Vec<(AccountId, LocalWrite)>,
    /// Off-screen renders of the conversations next to the open one; replaced (and so
    /// cancelled) whenever the selection moves.
    prerender: Option<Task<()>>,
    /// Background download of attachments the reader would fetch on open.
    prefetching: bool,
    first_frame_logged: bool,
    palette: Option<palette::CommandPalette>,
    /// Where mail was last moved to in this account, newest first, for the Move picker.
    recent_moves: Vec<MailboxView>,
    /// When this window opened; mail older than this is never announced as new.
    session_started: i64,
    /// Drafts discarded, closed empty or moved to another From account while a save of
    /// them was still running; the save removes them again when it lands.
    unwanted_drafts: Arc<Mutex<HashSet<DraftId>>>,
    /// The message list draws only the rows in view; it keeps the rows it was last given
    /// so a change re-measures just the rows that differ.
    list_state: ListState,
    shown_rows: std::rc::Rc<std::cell::RefCell<Vec<ListRow>>>,
    /// Counts reloads of the data `list_rows` reads, so a repaint can tell nothing changed.
    list_data_generation: u64,
    rows_key: std::cell::RefCell<Option<RowsKey>>,
    /// Rows shown that are not day headings, for the count beside the title.
    rows_total: std::cell::Cell<usize>,
    /// How many of those rows are unread, for the list's title line.
    rows_unread: std::cell::Cell<usize>,
    /// Unread conversations in the Other tab of the Inbox, for its tab label.
    other_unread: usize,
    /// The calendar event behind each invitation in the list/reader, by (account, iCalendar UID):
    /// populated on thread/mail/calendar refresh, never queried synchronously in render.
    invite_events: HashMap<(AccountId, String), Option<Event>>,
    /// Incoming RFC 8098 read receipts matched to outgoing messages in the open thread,
    /// keyed by the sent message's local id. Populated in `load_thread`, never in `render()`.
    thread_read_receipts: HashMap<MessageId, Vec<ConfirmedReadReceipt>>,
    /// The row layout the list's cached heights were measured with.
    row_layout: std::cell::RefCell<Option<RowLayout>>,
    drafts: Vec<Draft>,
    outbox: Vec<Draft>,
    status: AccountStatus,
    /// Messages of the active account still queued for download (status bar).
    queued_downloads: usize,
    /// Opened messages whose bodies are downloading now, ahead of the queue.
    pub(crate) bodies_loading: HashSet<MessageId>,

    selected: Option<ConversationRef>,
    /// The rows picked with Ctrl/Shift-click, Shift-arrows or Ctrl-A, `selected` among
    /// them. Empty for a plain single selection. Bulk actions act on these rows.
    marked: BTreeSet<ConversationRef>,
    outbox_selected: Option<DraftId>,
    outbox_preview: Option<reader::OutboxPreview>,
    outbox_preview_gen: u64,
    thread: Vec<Message>,
    thread_revision: u64,
    thread_history: HashMap<MessageId, String>,
    thread_history_revision: u64,
    thread_history_generation: Arc<AtomicU64>,
    thread_history_task: Option<Task<()>>,
    thread_history_pending: bool,
    live_browser_messages: std::cell::RefCell<HashSet<String>>,
    expanded: BTreeSet<MessageId>,
    header_expanded: BTreeSet<MessageId>,
    remote_allowed: BTreeSet<MessageId>,
    remote_allowed_order: VecDeque<MessageId>,
    /// Attachment ids confirmed present on disk for the open thread.
    downloaded_attachments: HashSet<AttachmentId>,
    attachment_presence_gen: u64,
    /// Cached plain-text HTML per message in the open thread.
    plain_text_html_cache: std::cell::RefCell<HashMap<MessageId, reader::NativeText>>,
    plain_text_converting: std::cell::RefCell<HashMap<MessageId, u64>>,
    browser_retry_missed: bool,
    /// The message whose sender's contact card is open.
    /// The name whose card is pinned under a message header: the message and the lower-cased
    /// address.
    pub(crate) contact_card: Option<(MessageId, String)>,
    /// Lower-cased address → position in `contacts`.
    contact_index: HashMap<String, usize>,
    /// Contacts loaded in the background from other accounts, cached per account so syncing
    /// one account refreshes only that account without re-reading unchanged address books or
    /// blocking the UI thread.
    other_contacts_by_account: HashMap<AccountId, Vec<Contact>>,
    other_contacts: Vec<(AccountId, Contact)>,
    other_contact_index: HashMap<String, usize>,
    other_contacts_generation: u64,
    other_contacts_for_generation: HashMap<AccountId, u64>,
    // Contacts module state.
    pub(crate) contacts: Vec<Contact>,
    /// Cached filtered indices into `contacts` and virtualized list state.
    pub(crate) filtered_contacts: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
    pub(crate) contact_list_state: ListState,
    pub(crate) contact_list_focus: FocusHandle,
    pub(crate) contacts_book_count: usize,
    /// Where the open account's contacts live; set with the contacts.
    pub(crate) contacts_source: contacts::ContactsSource,
    pub(crate) contact_selected: Option<String>,
    pub(crate) contact_search: Entity<InputState>,
    pub(crate) contact_query: String,
    pub(crate) contact_filter: contacts::ContactFilter,
    pub(crate) contact_form: Option<contacts::ContactForm>,
    /// An image or PDF attachment shown over the window.
    pub(crate) quick_look: Option<QuickLook>,
    /// First-page thumbnails of PDF attachments, rendered in the background (bounded).
    pub(crate) pdf_thumbs: HashMap<AttachmentId, PathBuf>,
    pub(crate) pdf_thumbs_order: VecDeque<AttachmentId>,
    pub(crate) pdf_thumbs_pending: HashSet<AttachmentId>,
    /// Inline images already encoded as `data:` URLs, prepared off the UI thread.
    pub(crate) inline_images: HashMap<AttachmentId, Option<String>>,
    pub(crate) inline_images_loading: HashSet<AttachmentId>,
    pub(crate) inline_images_revision: u64,
    /// Live isolated message documents; released when their reader surface closes.
    pub(crate) browser_bodies: std::cell::RefCell<HashMap<String, (reader::PreparedDocKey, usize, Entity<crate::browser_body::BrowserBody>)>>,
    pub(crate) prepared_docs: std::cell::RefCell<HashMap<String, reader::PreparedDoc>>,
    pub(crate) prerendered_docs: std::cell::RefCell<VecDeque<reader::PrerenderedDoc>>,
    pub(crate) preparing_docs: std::cell::RefCell<HashMap<String, reader::PreparedDocKey>>,
    composer: Option<Composer>,
    /// Set in a pop-out composer window: the main window it belongs to.
    composer_owner: Option<composer_window::WeakWindowOwner>,
    detached_composers: HashMap<DraftId, composer_window::DetachedComposer>,
    /// Set in a folder window ("Open in New Window"): the main window it belongs to.
    folder_owner: Option<composer_window::WeakWindowOwner>,
    /// In the main window: the folder windows opened from it.
    folder_windows: Vec<folder_window::FolderWindow>,
    /// Set in a standalone message window: the main window it belongs to.
    message_owner: Option<composer_window::WeakWindowOwner>,
    /// In the main window: the standalone message windows opened from it.
    message_windows: Vec<email_modal::MessageWindow>,
    /// The New/Rename folder dialog, when open.
    folder_prompt: Option<folder_manage::FolderPrompt>,
    /// The Snooze picker dialog, when open.
    snooze_modal: Option<snooze::SnoozeModal>,
    history: Option<history::HistoryState>,
    appearance: AppearancePreference,
    density: Density,
    reading_pane: ReadingPane,
    toolbar_layouts: overlook_core::toolbar::ToolbarLayouts,
    toolbar_more_open: bool,
    toolbar_editing: bool,
    /// Sidebar sections the user collapsed ("favorites", "account:<id>"); persisted.
    collapsed_sections: HashSet<String>,
    /// Folders of the accounts other than the active one, for the sidebar's account tree.
    /// The active account's are `labels`.
    account_labels: HashMap<AccountId, Vec<Label>>,
    /// Sidebar badges of the accounts other than the active one (the active one's are
    /// `counts`), including Drafts and Outbox; recounted in the background on every reload.
    account_counts: HashMap<AccountId, HashMap<MailboxView, usize>>,
    /// Each account's service mark, worked out once from its server settings. Cleared
    /// whenever the account list is reloaded.
    account_marks: std::cell::RefCell<HashMap<AccountId, account_mark::AccountMark>>,
    /// Accounts whose badges the next `reload` recounts; see `mark_counts_stale`.
    account_counts_stale: HashSet<AccountId>,
    /// A recount is running; what turns stale meanwhile is recounted when it ends.
    account_counts_running: bool,
    /// Focused Inbox: enabled per profile, with the selected tab.
    focused_enabled: bool,
    inbox_tab: FocusTab,
    /// Attachments being fetched right now.
    downloading: HashSet<AttachmentId>,
    /// "Back up mail…" is copying the profile.
    pub(crate) backing_up: bool,
    attachments_dir: PathBuf,

    // Calendar module state.
    pub(crate) module: Module,
    pub(crate) cal_view: CalView,
    pub(crate) cal_enabled_accounts: BTreeSet<AccountId>,
    pub(crate) cal_color_picker_open: Option<calendar::CalendarColorTarget>,
    pub(crate) cal_subscriptions: Vec<CalendarSubscription>,
    pub(crate) cal_subscription_modal: Option<calendar_subscription::SubscriptionModal>,
    pub(crate) cal_sub_syncing: HashSet<CalendarSubscriptionId>,
    pub(crate) cal_sub_next_retry: HashMap<CalendarSubscriptionId, i64>,
    pub(crate) cal_sub_needs_expansion: Vec<CalendarSubscriptionId>,
    pub(crate) cal_sub_expanding: HashSet<CalendarSubscriptionId>,
    pub(crate) cal_sub_modal_seq: u64,
    pub(crate) cal_anchor: i64,
    pub(crate) cal_events: Vec<Event>,
    pub(crate) calendars: Vec<Calendar>,
    pub(crate) cal_selected: Option<EventId>,
    /// The event whose details list all of its guests.
    pub(crate) cal_guests_expanded: Option<EventId>,
    /// Event and lower-cased email whose guest contact card is pinned open in event details.
    pub(crate) cal_contact_card: Option<(EventId, String)>,
    /// The event whose details are open in a modal, after a double click.
    pub(crate) cal_event_modal: Option<EventId>,
    /// Holds the modal's keyboard focus, which keeps the calendar's keys from acting behind it.
    pub(crate) cal_modal_focus: FocusHandle,
    /// The modal's size. A size dragged for one event carries over to the next.
    pub(crate) cal_modal_size: calendar::EventModalSize,
    /// The drag resizing the modal.
    pub(crate) cal_modal_resize: Option<calendar::EventModalResize>,
    /// The event details' scroll position, in the side panel or the modal.
    pub(crate) cal_detail_scroll: ScrollHandle,
    /// Running while a first click holds the side panel back, in case a second click follows.
    pub(crate) cal_panel_wait: Option<Task<()>>,
    pub(crate) cal_status: SyncState,
    pub(crate) caldav_connection: Option<CalendarConnection>,
    pub(crate) caldav_cached: bool,
    pub(crate) caldav_last_sync: Option<i64>,
    pub(crate) caldav_changes: Vec<CalDavChange>,
    pub(crate) caldav_previews: HashMap<OperationId, String>,
    pub(crate) caldav_uncached_accounts: Vec<AccountId>,
    pub(crate) show_caldav_changes: bool,
    caldav_syncing: HashMap<AccountId, CalendarConnectionId>,
    caldav_next_retry: HashMap<AccountId, i64>,
    caldav_requested: HashSet<AccountId>,
    pub(crate) reader_scroll: ScrollHandle,
    pub(crate) cal_scroll: ScrollHandle,
    pub(crate) cal_scrolled_for: std::cell::Cell<Option<(CalView, i64)>>,
    pub(crate) cal_focus: FocusHandle,
    pub(crate) new_event: Option<NewEvent>,
    /// "This event / this and following / all" question pending for a repeating event.
    pub(crate) cal_scope_prompt: Option<calendar::ScopePrompt>,
    /// An event being dragged in the time grid.
    pub(crate) cal_drag: Option<calendar::CalDrag>,
    pub(crate) cal_range_drag: Option<calendar::CalRangeDrag>,
    /// The left button just went down on an event, for the column underneath to see.
    pub(crate) cal_press_on_event: bool,
    /// Memoized sanitized event description for the currently viewed calendar event.
    pub(crate) cal_desc_cache: std::cell::RefCell<Option<(EventId, String, String)>>,
    pub(crate) prefs: Prefs,
    pub(crate) account_prefs: HashMap<AccountId, AccountPrefs>,
    pub(crate) settings: Option<SettingsState>,
    /// The IMAP/POP3 account dialog, when open.
    pub(crate) account_setup: Option<AccountSetup>,
    /// The add-account page is open over the mail window (from Settings or the account
    /// menu), with the accounts there were when it opened: one more closes it.
    pub(crate) adding_account: Option<BTreeSet<AccountId>>,
    pub(crate) update: UpdateState,
    /// Generation counter for delayed mark-as-read timers.
    mark_read_generation: u64,
    last_sync_tick: i64,
    sidebar_width: f32,
    sidebar_collapsed: SidebarCollapsed,
    list_width: f32,
    list_height: f32,
    pane_save_task: Option<Task<()>>,
    panes: Entity<ResizableState>,
    content_panes_h: Entity<ResizableState>,
    content_panes_v: Entity<ResizableState>,

    /// In-flight sync runs keyed by account → provider generation at sync start.
    syncing: HashMap<AccountId, u64>,
    sync_requested: HashSet<AccountId>,
    /// Accounts whose next sync checks everything against the server and repairs drift:
    /// all of them at start-up, and every one when the Sync button is pressed.
    verify_pending: HashSet<AccountId>,
    /// Checks the user asked for (the Sync button), whose result is shown.
    verify_announce: HashSet<AccountId>,
    /// Earliest time (unix ms) a background sync may start again, per account, after a
    /// temporary failure or rate limit. Manual Sync now ignores it.
    next_retry: HashMap<AccountId, i64>,
    retry_attempts: HashMap<AccountId, u32>,
    _subscriptions: Vec<Subscription>,
}

impl MailWindow {
    pub fn new(
        store: Arc<Store>,
        sample: SampleProvider,
        accounts: Vec<Account>,
        active: Option<AccountId>,
        setup: WindowSetup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        tracing::debug!("startup: window opening after {} ms", crate::since_start_ms());
        let account = accounts.iter().find(|a| Some(&a.id) == active.as_ref()).or_else(|| accounts.first()).cloned().unwrap_or_else(no_account);
        let reminder_service = matches!(setup, WindowSetup::ReminderService(_));
        let (appearance, composer_owner, folder_owner, message_owner, shared_providers, folder, message_view) = match setup {
            WindowSetup::Mail(appearance) | WindowSetup::ReminderService(appearance) => (appearance, None, None, None, None, None, None),
            WindowSetup::Composer { appearance, owner, providers } => (appearance, Some(owner.downgrade()), None, None, Some(providers), None, None),
            WindowSetup::Folder { appearance, owner, providers, account, view } => (appearance, None, Some(owner.downgrade()), None, Some(providers), Some((account, view)), None),
            WindowSetup::Message { appearance, owner, providers, account, view } => (appearance, None, None, Some(owner.downgrade()), Some(providers), None, Some((account, view))),
        };
        #[cfg(target_os = "macos")]
        if !reminder_service {
            window.set_window_title(if composer_owner.is_some() {
                "Compose"
            } else if folder_owner.is_some() {
                "Mail Folder"
            } else if message_owner.is_some() {
                "Message"
            } else {
                "Overlook"
            });
        }
        let detached = composer_owner.is_some() || folder_owner.is_some() || message_owner.is_some();
        let offline = store.offline_account().unwrap_or_else(|e| {
            tracing::warn!("could not set up offline folders: {e}");
            Account::offline()
        });
        let last_mail_account = Some(account.id.clone()).filter(|id| !id.0.is_empty());
        // A folder or message window opens on its own account, whatever the main window shows.
        let account = match folder.as_ref().or(message_view.as_ref()) {
            Some((id, _)) if id == &offline.id => offline.clone(),
            Some((id, _)) => accounts.iter().find(|a| &a.id == id).cloned().unwrap_or(account),
            None => account,
        };
        let mut providers: HashMap<AccountId, providers::AccountProviders> = shared_providers.unwrap_or_default();
        let provider_issues = HashMap::new();
        let mut providers_loading = HashSet::new();
        let mut accounts_to_load: Vec<Account> = Vec::new();
        for a in accounts.iter().filter(|_| !detached) {
            if a.provider == ProviderKind::Sample {
                providers.insert(a.id.clone(), providers::AccountProviders::new(Arc::new(sample.clone()), Some(Arc::new(sample.clone()))));
            } else {
                providers_loading.insert(a.id.clone());
                accounts_to_load.push(a.clone());
            }
        }
        if !detached {
            providers.insert(offline.id.clone(), providers::offline_providers());
        }
        if !detached { cx.set_global(AppearanceGlobal(appearance)); }
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search mail (to:, from:, subject:, has:…)"));
        let contact_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search contacts"));
        let mut subs = Vec::new();
        tracing::debug!("startup: accounts loaded after {} ms", crate::since_start_ms());
        let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel::<AccountId>();
        subs.push(cx.subscribe_in(&contact_search, window, |this, state, event: &InputEvent, _window, cx| {
            match event {
                InputEvent::Change => {
                    this.contact_query = state.read(cx).value().to_string();
                    this.rebuild_filtered_contacts();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.select_first_filtered_contact(cx);
                }
                _ => {}
            }
        }));
        subs.push(cx.subscribe_in(&search_input, window, |this, state, event: &InputEvent, window, cx| match event {
            InputEvent::Focus => {
                this.search_autocomplete.open = true;
                this.search_autocomplete.snapshot_value.clear();
                this.refresh_search_suggestions(window, cx);
            }
            InputEvent::Blur => this.close_search_autocomplete(cx),
            InputEvent::Change => {
                let value = state.read(cx).value().to_string();
                if !search::should_apply_search_input_change(&this.search_query, &value) {
                    return;
                }
                this.search_autocomplete.open = true;
                this.set_search(value, window, cx);
                this.refresh_search_suggestions(window, cx);
            }
            InputEvent::AcceptSuggestion => {
                this.accept_search_suggestion(None, window, cx);
            }
            InputEvent::PressEnter { .. } => {
                if this.search_autocomplete.open
                    && this.search_autocomplete.user_navigated
                    && !this.search_autocomplete.suggestions.is_empty()
                {
                    this.accept_search_suggestion(None, window, cx);
                } else {
                    this.close_search_autocomplete(cx);
                    this.list_focus.focus(window, cx);
                }
            }
        }));
        subs.push(cx.observe_in(&search_input, window, |this, state, window, cx| {
            if this.search_autocomplete.open && state.read(cx).focus_handle(cx).is_focused(window) {
                this.refresh_search_suggestions(window, cx);
            }
        }));
        subs.push(window.observe_window_appearance(|window, cx| {
            let pref = cx.global::<AppearanceGlobal>().0;
            theme::apply_preference(pref, theme::system_appearance(window.appearance()), cx);
        }));

        let density = store.setting::<Density>("density").ok().flatten().unwrap_or_default();
        let reading_pane = store.setting::<ReadingPane>("reading_pane").ok().flatten().unwrap_or_default();
        let toolbar_layouts = store.setting::<overlook_core::toolbar::ToolbarLayouts>("toolbar.layouts").ok().flatten().unwrap_or_default();
        let sidebar_width = store.setting::<f32>("panes.sidebar").ok().flatten().unwrap_or(232.);
        let sidebar_collapsed = store
            .setting::<SidebarCollapsed>("panes.sidebar_collapsed")
            .ok()
            .flatten()
            .unwrap_or_default();
        let collapsed_sections: HashSet<String> = store.setting::<Vec<String>>("sidebar.collapsed").ok().flatten().unwrap_or_default().into_iter().collect();
        let focused_enabled = store.setting::<bool>("focused_inbox").ok().flatten().unwrap_or(true);
        let prefs: Prefs = store.setting::<Prefs>("prefs").ok().flatten().unwrap_or_default();
        if !detached { crate::notify::set_mirror(prefs.omarchy_notifications); }
        if !detached {
            overlook_core::tz::set_clock_24h(prefs.clock_24h);
            overlook_core::tz::set_override(prefs.time_zone.as_ref()).ok();
        }
        let update_last_check = store.setting::<i64>("update.last_check").ok().flatten().unwrap_or(0);
        let update_dismissed = store.setting::<String>("update.dismissed").ok().flatten();
        let account_prefs: HashMap<AccountId, AccountPrefs> = accounts
            .iter()
            .map(|a| (a.id.clone(), store.setting::<AccountPrefs>(&format!("account_prefs:{}", a.id.0)).ok().flatten().unwrap_or_default().normalized()))
            .collect();
        let startup_module = match prefs.startup_module {
            StartupModule::Mail => Module::Mail,
            StartupModule::Calendar => Module::Calendar,
            StartupModule::LastUsed => match store.setting::<String>("last_module").ok().flatten().as_deref() {
                Some("calendar") => Module::Calendar,
                Some("contacts") => Module::Contacts,
                _ => Module::Mail,
            },
        };
        let attachments_dir = crate::data_dir().join("attachments");
        let list_width = store.setting::<f32>("panes.list").ok().flatten().unwrap_or(340.);
        let list_height = store.setting::<f32>("panes.list_height").ok().flatten().unwrap_or(300.);
        let outgoing_dir = crate::data_dir().join("outgoing");
        let cal_enabled_accounts = calendar::load_calendar_enabled_accounts(&store, &accounts, &account.id);

        let mut this = Self {
            focus_handle: cx.focus_handle(),
            list_focus: cx.focus_handle(),
            store,
            sample,
            accounts,
            providers,
            providers_loading,
            provider_generation: HashMap::new(),
            account_servers: HashMap::new(),
            idle_watchers: HashMap::new(),
            idle_events: idle_tx,
            provider_issues,
            removing_accounts: HashSet::new(),
            signin: None,
            account,
            offline,
            last_mail_account,
            offline_moving: HashSet::new(),
            offline_doomed: Vec::new(),
            offline_kept: 0,
            time_zone: overlook_core::tz::current_zone(),
            time_zone_revision: overlook_core::tz::revision(),
            time_zone_pending: false,
            time_zone_prompt: None,
            outgoing_dir,
            view: MailboxView::Kind(LabelKind::Inbox),
            all_inboxes: false,
            filter: ListFilter::All,
            unread_selection: None,
            search_input,
            search_query: String::new(),
            search_autocomplete: search::SearchAutocompleteState::default(),
            search_coverage: String::new(),
            local_search_coverage: String::new(),
            local_search_hits: None,
            search_generation: 0,
            online_search: OnlineSearch::Idle,
            labels: Vec::new(),
            conversations: Vec::new(),
            counts: HashMap::new(),
            account_message_count: 0,
            mail_index: MailIndex::default(),
            mail_index_account: None,
            other_indexes: HashMap::new(),
            other_indexes_lru: VecDeque::new(),
            mail_index_generation: 0,
            local_writes: Arc::new(Mutex::new(VecDeque::new())),
            local_in_flight: Vec::new(),
            prerender: None,
            prefetching: false,
            first_frame_logged: false,
            palette: None,
            recent_moves: Vec::new(),
            session_started: now(),
            unwanted_drafts: Arc::new(Mutex::new(HashSet::new())),
            list_state: ListState::new(0, ListAlignment::Top, px(600.)),
            shown_rows: Default::default(),
            list_data_generation: 0,
            rows_key: Default::default(),
            rows_total: Default::default(),
            rows_unread: Default::default(),
            other_unread: 0,
            invite_events: HashMap::new(),
            thread_read_receipts: HashMap::new(),
            row_layout: Default::default(),
            drafts: Vec::new(),
            outbox: Vec::new(),
            status: AccountStatus::default(),
            queued_downloads: 0,
            bodies_loading: HashSet::new(),
            selected: None,
            marked: BTreeSet::new(),
            outbox_selected: None,
            outbox_preview: None,
            outbox_preview_gen: 0,
            thread: Vec::new(),
            thread_revision: 0,
            thread_history: HashMap::new(),
            thread_history_revision: 0,
            thread_history_generation: Arc::new(AtomicU64::new(0)),
            thread_history_task: None,
            thread_history_pending: false,
            live_browser_messages: Default::default(),
            expanded: BTreeSet::new(),
            header_expanded: BTreeSet::new(),
            remote_allowed: BTreeSet::new(),
            remote_allowed_order: VecDeque::new(),
            downloaded_attachments: HashSet::new(),
            attachment_presence_gen: 0,
            plain_text_html_cache: std::cell::RefCell::new(HashMap::new()),
            plain_text_converting: std::cell::RefCell::new(HashMap::new()),
            browser_retry_missed: false,
            quick_look: None,
            contact_card: None,
            contact_index: HashMap::new(),
            other_contacts_by_account: HashMap::new(),
            other_contacts: Vec::new(),
            other_contact_index: HashMap::new(),
            other_contacts_generation: 0,
            other_contacts_for_generation: HashMap::new(),
            contacts_source: Default::default(),
            contacts: Vec::new(),
            filtered_contacts: Default::default(),
            contact_list_state: ListState::new(0, ListAlignment::Top, px(600.)),
            contact_list_focus: cx.focus_handle(),
            contacts_book_count: 0,
            contact_selected: None,
            contact_search,
            contact_query: String::new(),
            contact_filter: contacts::ContactFilter::All,
            contact_form: None,
            pdf_thumbs: HashMap::new(),
            pdf_thumbs_order: VecDeque::new(),
            pdf_thumbs_pending: HashSet::new(),
            inline_images: HashMap::new(),
            inline_images_loading: HashSet::new(),
            inline_images_revision: 0,
            browser_bodies: std::cell::RefCell::new(HashMap::new()),
            prepared_docs: std::cell::RefCell::new(HashMap::new()),
            prerendered_docs: std::cell::RefCell::new(VecDeque::new()),
            preparing_docs: std::cell::RefCell::new(HashMap::new()),
            composer: None,
            composer_owner,
            detached_composers: HashMap::new(),
            folder_owner,
            folder_windows: Vec::new(),
            message_owner,
            message_windows: Vec::new(),
            folder_prompt: None,
            snooze_modal: None,
            history: None,
            appearance,
            density,
            reading_pane,
            toolbar_layouts,
            toolbar_more_open: false,
            toolbar_editing: false,
            collapsed_sections,
            account_labels: HashMap::new(),
            account_counts: HashMap::new(),
            account_marks: Default::default(),
            account_counts_stale: HashSet::new(),
            account_counts_running: false,
            focused_enabled,
            inbox_tab: FocusTab::Focused,
            downloading: HashSet::new(),
            backing_up: false,
            attachments_dir,
            module: startup_module,
            cal_view: CalView::Week,
            cal_enabled_accounts,
            cal_color_picker_open: None,
            cal_subscriptions: Vec::new(),
            cal_subscription_modal: None,
            cal_sub_syncing: HashSet::new(),
            cal_sub_next_retry: HashMap::new(),
            cal_sub_needs_expansion: Vec::new(),
            cal_sub_expanding: HashSet::new(),
            cal_sub_modal_seq: 0,
            cal_anchor: overlook_core::tz::day_start(now()),
            cal_events: Vec::new(),
            calendars: Vec::new(),
            cal_selected: None,
            cal_guests_expanded: None,
            cal_contact_card: None,
            cal_event_modal: None,
            cal_modal_focus: cx.focus_handle(),
            cal_modal_size: calendar::EventModalSize::default(),
            cal_modal_resize: None,
            cal_detail_scroll: ScrollHandle::new(),
            cal_panel_wait: None,
            cal_status: SyncState::Offline,
            caldav_connection: None,
            caldav_cached: false,
            caldav_last_sync: None,
            caldav_changes: Vec::new(),
            caldav_previews: HashMap::new(),
            caldav_uncached_accounts: Vec::new(),
            show_caldav_changes: false,
            caldav_syncing: HashMap::new(),
            caldav_next_retry: HashMap::new(),
            caldav_requested: HashSet::new(),
            reader_scroll: ScrollHandle::new(),
            cal_scroll: ScrollHandle::new(),
            cal_scrolled_for: std::cell::Cell::new(None),
            cal_focus: cx.focus_handle(),
            new_event: None,
            cal_scope_prompt: None,
            cal_drag: None,
            cal_range_drag: None,
            cal_press_on_event: false,
            cal_desc_cache: std::cell::RefCell::new(None),
            update: UpdateState {
                install: InstallKind::detect(),
                latest: None,
                phase: UpdatePhase::Idle,
                progress: None,
                last_check: update_last_check,
                last_result: None,
                dismissed: update_dismissed,
            },
            prefs,
            account_prefs,
            settings: None,
            account_setup: None,
            adding_account: None,
            mark_read_generation: 0,
            last_sync_tick: now(),
            sidebar_width,
            sidebar_collapsed,
            list_width,
            list_height,
            pane_save_task: None,
            panes: cx.new(|_| ResizableState::default()),
            content_panes_h: cx.new(|_| ResizableState::default()),
            content_panes_v: cx.new(|_| ResizableState::default()),
            syncing: HashMap::new(),
            sync_requested: HashSet::new(),
            verify_pending: HashSet::new(),
            verify_announce: HashSet::new(),
            next_retry: HashMap::new(),
            retry_attempts: HashMap::new(),
            _subscriptions: subs,
        };
        this.refresh_account_metadata();
        this.load_recent_moves();
        this.count_kept_offline_mail();
        // Main and folder windows can own composers too. Native close and explicit Quit
        // must both finish their saves before the editor and its debounce timer go away.
        if !reminder_service {
            let editor = cx.weak_entity();
            crate::lifecycle::add_editor(window.window_handle(), editor.clone(), cx);
            window.on_window_should_close(cx, move |window, cx| {
                editor.update(cx, |this, cx| this.prepare_composer_window_close(window, cx)).unwrap_or(true)
            });
        }
        // Every window starts with every other account's badges to count: the first
        // `reload` recounts them, in the main window and in a folder window alike.
        this.mark_all_counts_stale();
        // A composer shares providers and the store, but never starts a second
        // synchronization loop, IDLE watcher or update checker.
        if let Some((_, view)) = folder {
            this.module = Module::Mail;
            this.select_view(view, window, cx);
            this.focus_current_module(window, cx);
            return this;
        }
        if let Some((_, view)) = message_view {
            this.module = Module::Mail;
            this.view = view;
            this.reload_contacts();
            this.refresh_other_contacts(cx);
            return this;
        }
        if detached {
            this.reload_contacts();
            return this;
        }
        // Folder windows go when the main window goes.
        let main_window = window.window_handle().window_id();
        let me = cx.weak_entity();
        this._subscriptions.push(cx.on_window_closed(move |cx, closed| {
            if closed == main_window {
                me.update(cx, |this, cx| this.close_folder_windows(cx)).ok();
            }
        }));
        // The main window opens again after running in the background (`lifecycle`); what
        // follows only a process start happens once.
        let first_start = !MAIN_WINDOW_OPENED.swap(true, std::sync::atomic::Ordering::Relaxed);
        let hidden = reminder_service || cx.graphical_environment().is_none();
        // The watchdog reports any stall of this thread (see `watchdog.rs`).
        crate::watchdog::start();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            if this.upgrade().is_none() {
                break;
            }
            crate::watchdog::beat();
        })
        .detach();
        // Keep a Chromium started so the first message opens without its launch (paused while
        // hidden: see `browser_engine::set_prewarm`).
        crate::browser_engine::set_plain_text_only(this.prefs.prefer_plain_text);
        crate::browser_engine::prewarm();
        cx.spawn(async move |this, cx| loop {
            let found = cx.background_spawn(async { crate::browser_engine::detect_browser() }).await;
            if this.update(cx, |this, cx| {
                if found { this.browser_retry_missed = false; }
                cx.notify();
            }).is_err() {
                break;
            }
            loop {
                cx.background_executor().timer(Duration::from_secs(30)).await;
                if this.upgrade().is_none() { return; }
                if !crate::browser_engine::browser_available() { break; }
            }
        })
        .detach();
        this.refresh_other_contacts(cx);
        // A fresh process has not reached any provider yet: say so until a probe succeeds.
        for a in this.accounts.clone().into_iter().filter(|_| first_start) {
            if !this.providers_loading.contains(&a.id) {
                if this.provider_issues.contains_key(&a.id) {
                    let _ = this.store.set_sync_state(&a.id, &SyncState::SignInRequired, None);
                } else if !this.connected(&a.id) {
                    let _ = this.store.set_sync_state(&a.id, &SyncState::Offline, None);
                }
            }
        }
        let _ = this.store.wake_due_snoozes(now());
        this.reload(cx);
        if this.selected.is_none() {
            if let Some(first) = this.conversations.first().map(|c| this.row_ref(c)) {
                this.set_selected(Some(first));
                this.load_thread(cx);
            }
        }
        if !reminder_service {
            this.focus_current_module(window, cx);
        }
        // Synchronize on startup for every reachable account; queued work from a previous
        // session is replayed before anything else happens.
        // A fresh start checks every account's folders and messages against the server once.
        if first_start {
            this.verify_pending = this.accounts.iter().map(|a| a.id.clone()).collect();
            cx.spawn(async move |_, _| {
                spawn_blocking_io(prune_temp_cache_dirs).await;
            })
            .detach();
        }
        // Load system keyring credentials & providers off the UI thread so startup never stalls.
        if !accounts_to_load.is_empty() {
            let store = this.store.clone();
            let sample = this.sample.clone();
            cx.spawn_in(window, async move |this, cx| {
                let loaded = spawn_blocking_io(move || {
                    accounts_to_load
                        .into_iter()
                        .map(|a| {
                            let res = providers::providers_for(&a, &sample, &store);
                            (a, res)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                let _ = this.update_in(cx, |this, window, cx| {
                    tracing::debug!("startup: sign-ins loaded asynchronously after {} ms", crate::since_start_ms());
                    for (a, res) in loaded {
                        this.providers_loading.remove(&a.id);
                        let still_exists = this.accounts.iter().any(|x| x.id == a.id) && !this.removing_accounts.contains(&a.id);
                        let untouched = this.provider_generation.get(&a.id).copied().unwrap_or(0) == 0 && !this.providers.contains_key(&a.id);
                        if !still_exists || !untouched {
                            continue;
                        }
                        match res {
                            Ok(p) => {
                                this.providers.insert(a.id.clone(), p);
                                this.provider_issues.remove(&a.id);
                            }
                            Err(providers::ProviderIssue::SignInRequired(reason)) => {
                                this.provider_issues.insert(a.id.clone(), reason);
                                if first_start {
                                    let _ = this.store.set_sync_state(&a.id, &SyncState::SignInRequired, None);
                                }
                            }
                        }
                    }
                    this.refresh_idle_watchers();
                    this.refresh_settings_cache();
                    this.sync_all(window, cx);
                    this.fetch_conversation_extras(window, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        this.sync_all(window, cx);
        if first_start {
            // Offline folders: older ones get a place on disk, and files catch up.
            this.start_offline_files(cx);
        }
        // IMAP IDLE: one thread per account asks for a sync the moment the Inbox changes.
        this.watch_idle_events(idle_rx, window, cx);
        this.refresh_idle_watchers();
        this.watch_system_time_zone(window, cx);
        // `OVERLOOK_SIGN_IN=gmail` opens the Google sign-in immediately (first-run helper).
        // It doesn't belong in a window nobody can see.
        let launch_helper = if first_start && !hidden { std::env::var("OVERLOOK_SIGN_IN") } else { Err(std::env::VarError::NotPresent) };
        // `icloud`, `yahoo`, `aol`: a guided app-password service, by its short name.
        let guided = launch_helper.as_deref().ok().and_then(|name| overlook_provider::app_passwords::GUIDES.iter().copied().find(|g| g.short_name.eq_ignore_ascii_case(name)));
        match launch_helper.as_deref() {
            Ok("gmail") => this.start_google_sign_in(None, window, cx),
            Ok("microsoft") => this.open_microsoft_setup(window, cx),
            Ok(_) if guided.is_some() => this.open_guided_setup(guided.expect("checked"), window, cx),
            Ok("imap") => this.open_account_setup(ProviderKind::Imap, SetupMode::New, window, cx),
            Ok("pop3") => this.open_account_setup(ProviderKind::Pop3, SetupMode::New, window, cx),
            // With no account, the window is the add-account page (`welcome.rs`), which also
            // offers the sample mailbox.
            _ => {}
        }

        // First update check shortly after launch, then once a day from the periodic loop.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(20)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.prefs.check_for_updates && now() - this.update.last_check > 6 * 3_600_000 {
                    this.check_for_updates(false, window, cx);
                }
            });
        })
        .detach();

        // Periodic synchronization while accounts are reachable, plus snooze wakeup checks.
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(15)).await;
            let alive = this.update_in(cx, |this, window, cx| {
                this.check_due_snoozes(cx);
                if this.prefs.check_for_updates && now() - this.update.last_check > 24 * 3_600_000 {
                    this.check_for_updates(false, window, cx);
                }
                let interval = u64::from(this.prefs.sync_interval_secs.max(15));
                let due = now() - this.last_sync_tick >= (interval as i64) * 1000;
                if due {
                    this.last_sync_tick = now();
                    this.sync_all(window, cx);
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        this
    }

    /// Carries out a request from a later launch that needs the main window
    /// (`lifecycle::serve`): open a mailto link, or re-read the desktop theme.
    pub(crate) fn serve_launch(&mut self, request: crate::single_instance::Request, window: &mut Window, cx: &mut Context<Self>) {
        use crate::single_instance::Request;
        match request {
            Request::Show(_) => window.activate_window(),
            Request::Quit | Request::Reminders(_) => {}
            Request::SyncNow => self.sync_now(window, cx),
            // Omarchy's theme-set hook asks for the desktop theme to be read again.
            Request::ReloadTheme => {
                theme::apply_preference(self.appearance, theme::system_appearance(window.appearance()), cx);
            }
            Request::Mailto(link) => {
                if let Some(m) = overlook_core::mailto::parse(&link) {
                    self.compose_mailto(m, window, cx);
                    window.activate_window();
                }
            }
        }
    }

    /// Unread Inbox mail across accounts, as the sidebar's Inbox badges count it: for the
    /// tray icon.
    pub(crate) fn unread_inbox_total(&self) -> usize {
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let active = self.counts.get(&inbox).copied().unwrap_or(0);
        let others: usize = self
            .account_counts
            .iter()
            .filter(|(id, _)| **id != self.account.id)
            .filter_map(|(_, counts)| counts.get(&inbox))
            .sum();
        active + others
    }

    /// A package upgrade installed `version` while this one kept running: the update banner
    /// offers the restart into it.
    pub(crate) fn offer_restart_into(&mut self, version: String, cx: &mut Context<Self>) {
        if matches!(self.update.phase, UpdatePhase::Downloading | UpdatePhase::ReadyToRestart) {
            return;
        }
        let tag = format!("v{version}");
        self.update.latest = Some(ReleaseInfo {
            html_url: format!("https://github.com/{}/releases/tag/{tag}", updater::REPO),
            version,
            tag,
            notes: String::new(),
            assets: Vec::new(),
        });
        self.update.phase = UpdatePhase::ReadyToRestart;
        cx.notify();
    }

    /// False when the device has no accounts and the window shows "Add an account".
    pub(crate) fn has_account(&self) -> bool {
        !self.accounts.is_empty()
    }

    fn load_sample_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match crate::seed_sample_account(&self.store) {
            Ok(sample) => {
                self.bump_provider_generation(&sample.id);
                self.providers.insert(sample.id.clone(), providers::AccountProviders::new(Arc::new(self.sample.clone()), Some(Arc::new(self.sample.clone()))));
                self.accounts = self.store.accounts().unwrap_or_default();
                self.refresh_account_metadata();
                self.switch_account(sample.id, window, cx);
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t load the sample mailbox: {e}")),
        }
    }

    pub(crate) fn bump_provider_generation(&mut self, id: &AccountId) -> u64 {
        let entry = self.provider_generation.entry(id.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub(crate) fn refresh_account_metadata(&mut self) {
        self.account_servers.clear();
        for a in &self.accounts {
            if matches!(a.provider, ProviderKind::Imap | ProviderKind::Pop3) {
                let servers = self.store.servers(&a.id).ok().flatten();
                self.account_servers.insert(a.id.clone(), servers);
            }
        }
        self.account_marks.borrow_mut().clear();
    }

    pub(crate) fn allow_remote_for(&mut self, id: MessageId) {
        if self.remote_allowed.insert(id.clone()) {
            self.remote_allowed_order.push_back(id);
            while self.remote_allowed.len() > MAX_REMOTE_ALLOWED {
                if let Some(oldest) = self.remote_allowed_order.pop_front() {
                    self.remote_allowed.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    pub(crate) fn insert_pdf_thumb(&mut self, id: AttachmentId, path: PathBuf) {
        if !self.pdf_thumbs.contains_key(&id) {
            self.pdf_thumbs_order.push_back(id.clone());
        }
        self.pdf_thumbs.insert(id, path);
        while self.pdf_thumbs.len() > MAX_PDF_THUMBS {
            if let Some(oldest) = self.pdf_thumbs_order.pop_front() {
                self.pdf_thumbs.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn cache_other_index(&mut self, id: AccountId, index: MailIndex) {
        self.other_indexes_lru.retain(|existing| existing != &id);
        self.other_indexes_lru.push_back(id.clone());
        self.other_indexes.insert(id, index);
        let limit = if self.all_inboxes { MAX_OTHER_INDEXES.max(self.accounts.len()) } else { MAX_OTHER_INDEXES };
        while self.other_indexes.len() > limit {
            if let Some(evicted) = self.other_indexes_lru.pop_front() {
                self.other_indexes.remove(&evicted);
            } else {
                break;
            }
        }
    }

    pub(crate) fn all_inboxes_active(&self) -> bool {
        self.all_inboxes && self.has_account() && self.folder_owner.is_none() && !self.is_message_window()
    }

    pub(crate) fn set_show_all_inboxes(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs.show_all_inboxes == enabled {
            return;
        }
        self.prefs.show_all_inboxes = enabled;
        self.save_prefs(cx);
        if !enabled && self.all_inboxes {
            self.all_inboxes = false;
            self.select_view(MailboxView::Kind(LabelKind::Inbox), window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn open_all_inboxes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_account() {
            return;
        }
        if self.offline_active() {
            let back = self.writing_account();
            if !back.id.0.is_empty() {
                self.switch_account(back.id, window, cx);
            }
        }
        if !self.all_inboxes || self.has_active_search() {
            self.unread_selection = None;
        }
        if !self.search_query.is_empty() {
            self.search_query.clear();
            self.local_search_hits = None;
            self.local_search_coverage.clear();
            self.close_search_autocomplete(cx);
            let input = self.search_input.clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if self.composer.as_ref().is_some_and(|c| c.draft.kind != DraftKind::New) {
            self.close_composer(window, cx);
        }
        self.all_inboxes = true;
        self.view = MailboxView::Kind(LabelKind::Inbox);
        self.outbox_selected = None;
        self.outbox_preview = None;
        self.ensure_all_inboxes_indexes();
        self.refresh_mail();
        let others: Vec<AccountId> = self
            .accounts
            .iter()
            .filter(|a| a.id != self.account.id)
            .map(|a| a.id.clone())
            .collect();
        self.rebuild_mail_index(cx);
        for acct in others {
            self.rebuild_other_account_index(acct, cx);
        }
        if self.selected.is_none() || !self.conversations.iter().any(|c| Some(self.row_ref(c)) == self.selected) {
            self.set_selected(self.conversations.first().map(|c| self.row_ref(c)));
            self.marked.clear();
            self.expanded.clear();
            self.header_expanded.clear();
            self.load_thread(cx);
            self.fetch_conversation_extras(window, cx);
        }
        self.list_focus.focus(window, cx);
        cx.notify();
    }

    fn ensure_all_inboxes_indexes(&mut self) {
        let active = self.account.id.clone();
        if self.mail_index_account.as_ref() != Some(&active) && !active.0.is_empty() {
            self.mail_index = self.store.mail_index(&active).unwrap_or_default();
            self.mail_index_account = Some(active.clone());
            self.account_message_count = self.store.message_count(&active).unwrap_or(0);
        }
        let missing: Vec<AccountId> = self
            .accounts
            .iter()
            .filter(|a| a.id != active && !self.other_indexes.contains_key(&a.id))
            .map(|a| a.id.clone())
            .collect();
        for id in missing {
            let idx = self.store.mail_index(&id).unwrap_or_default();
            self.cache_other_index(id, idx);
        }
    }

    fn rebuild_other_account_index(&mut self, acct: AccountId, cx: &mut Context<Self>) {
        let store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let index = cx.background_spawn({
                let acct = acct.clone();
                async move { store.mail_index(&acct) }
            }).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accounts.iter().any(|a| a.id == acct) || this.account.id == acct {
                    return;
                }
                let has_pending = this.local_writes.lock().unwrap().iter().any(|(a, _)| a == &acct)
                    || this.local_in_flight.iter().any(|(a, _)| a == &acct);
                if has_pending {
                    return;
                }
                if let Ok(index) = index {
                    this.cache_other_index(acct.clone(), index);
                    if this.all_inboxes_active() {
                        this.refresh_mail();
                        cx.notify();
                    }
                    // The open conversation is this account's (All Inboxes): show what the
                    // sync brought, so the reader and Reply don't keep the old messages.
                    let open = this.selected.clone().filter(|sel| sel.account_id == acct);
                    if open.is_some_and(|sel| !this.message_ids_in(&sel).is_empty()) {
                        this.load_thread(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Total unread Inbox conversations across all connected accounts (respecting Focused Inbox).
    pub(crate) fn all_inboxes_unread_count(&self) -> usize {
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let focus = self.focused_enabled.then_some(FocusTab::Focused);
        self.accounts
            .iter()
            .map(|a| {
                if a.id == self.account.id {
                    self.counts.get(&inbox).copied().unwrap_or(0)
                } else if let Some(idx) = self.other_indexes.get(&a.id) {
                    idx.view_count_mode(&a.email, &inbox, focus, self.prefs.group_by_conversation)
                } else {
                    self.account_counts.get(&a.id).and_then(|c| c.get(&inbox)).copied().unwrap_or(0)
                }
            })
            .sum()
    }

    /// Unread count for the Focused tab badge in the list header.
    pub(crate) fn focused_inbox_unread_count(&self) -> usize {
        if self.all_inboxes_active() {
            self.all_inboxes_unread_count()
        } else {
            self.counts.get(&MailboxView::Kind(LabelKind::Inbox)).copied().unwrap_or(0)
        }
    }

    pub(crate) fn owner(&self) -> Address {
        Address::named(&self.account.display_name, &self.account.email)
    }

    pub(crate) fn owner_for(&self, id: &AccountId) -> Address {
        if let Some(a) = self.known_account(id) {
            Address::named(&a.display_name, &a.email)
        } else {
            self.owner()
        }
    }

    pub(crate) fn account_email(&self, id: &AccountId) -> String {
        self.known_account(id).map(|a| a.email).unwrap_or_else(|| self.account.email.clone())
    }

    /// Account label for switcher menus: shows the account's name and address whenever a
    /// distinct display/custom name exists, otherwise address and provider kind.
    pub(crate) fn account_menu_label(&self, account: &Account) -> String {
        let custom = self.account_prefs.get(&account.id).map(|p| p.name.as_str());
        format_account_menu_label(custom, &account.display_name, &account.email, self.account_kind_label(account))
    }

    /// The mail account to reply/forward from for `source`: always the message's own account
    /// when it is a connected mail account, falling back to `writing_account` for offline copies.
    pub(crate) fn reply_account_for(&self, source: &Message) -> Account {
        if !self.is_offline(&source.account_id) {
            if let Some(a) = self.accounts.iter().find(|a| a.id == source.account_id) {
                return a.clone();
            }
        }
        self.writing_account()
    }

    pub(crate) fn index_for(&self, id: &AccountId) -> Option<&MailIndex> {
        if self.mail_index_account.as_ref() == Some(id) {
            Some(&self.mail_index)
        } else {
            self.other_indexes.get(id)
        }
    }

    pub(crate) fn index_for_mut(&mut self, id: &AccountId) -> Option<&mut MailIndex> {
        if self.mail_index_account.as_ref() == Some(id) {
            Some(&mut self.mail_index)
        } else {
            self.other_indexes.get_mut(id)
        }
    }

    pub(crate) fn labels_for_account(&self, id: &AccountId) -> &[Label] {
        if self.mail_index_account.as_ref() == Some(id) {
            &self.labels
        } else if let Some(idx) = self.other_indexes.get(id) {
            idx.labels()
        } else {
            self.labels_of(id)
        }
    }

    pub(crate) fn row_ref(&self, summary: &ConversationSummary) -> ConversationRef {
        ConversationRef::for_summary(summary, self.prefs.group_by_conversation)
    }

    pub(crate) fn message_ids_in(&self, target: &ConversationRef) -> Vec<MessageId> {
        let Some(idx) = self.index_for(&target.account_id) else { return Vec::new() };
        if let Some(mid) = &target.message_id {
            return idx.message(mid).map(|_| vec![mid.clone()]).unwrap_or_default();
        }
        idx.message_ids_in(&target.id)
    }

    pub(crate) fn visible_message_ids_in(&self, target: &ConversationRef, view: &MailboxView) -> Vec<MessageId> {
        let Some(idx) = self.index_for(&target.account_id) else { return Vec::new() };
        let visible = idx.visible_message_ids_in(&target.id, view);
        if let Some(mid) = &target.message_id {
            visible.into_iter().filter(|id| id == mid).collect()
        } else {
            visible
        }
    }

    pub(crate) fn is_sample(&self, account: &AccountId) -> bool {
        self.accounts.iter().any(|a| &a.id == account && a.provider == ProviderKind::Sample)
    }

    /// Whether a sync attempt is worth starting for the account right now.
    pub(crate) fn connected(&self, account: &AccountId) -> bool {
        if self.is_sample(account) {
            self.sample.is_online()
        } else {
            self.providers.contains_key(account)
        }
    }

    pub(crate) fn active_issue(&self) -> Option<&String> {
        self.provider_issues.get(&self.account.id)
    }

    /// What the "fix the credentials" action is called for the active account.
    pub(crate) fn sign_in_again_label(&self) -> &'static str {
        sign_in_label_for(self.account.provider, self.oauth_issuer(&self.account.id).is_some())
    }

    /// Who an IMAP or POP3 account signs in through, when not with a password.
    /// Reads from cached server metadata (never queries SQLite in render paths).
    pub(crate) fn oauth_issuer(&self, account: &AccountId) -> Option<OAuthIssuer> {
        self.account_servers.get(account).and_then(|s| s.as_ref()).and_then(|s| s.oauth)
    }

    /// The service mark of `account`: its logo, or Overlook's IMAP, POP3 or own mark.
    /// Derived from cached server metadata without querying SQLite in render paths.
    pub(crate) fn account_mark(&self, account: &Account) -> account_mark::AccountMark {
        if let Some(mark) = self.account_marks.borrow().get(&account.id) {
            return *mark;
        }
        let servers = matches!(account.provider, ProviderKind::Imap | ProviderKind::Pop3)
            .then(|| self.account_servers.get(&account.id).and_then(|s| s.as_ref()))
            .flatten();
        let mark = account_mark::AccountMark::of(account, servers);
        self.account_marks.borrow_mut().insert(account.id.clone(), mark);
        mark
    }

    /// What kind of account this is, for account lists: "Microsoft" for an IMAP or POP3
    /// account that signs in with Microsoft, otherwise the provider's name.
    pub(crate) fn account_kind_label(&self, account: &Account) -> &'static str {
        match self.providers.get(&account.id) {
            Some(p) if p.microsoft.is_some() => OAuthIssuer::Microsoft.label(),
            Some(_) => account.provider.label(),
            None if matches!(account.provider, ProviderKind::Imap | ProviderKind::Pop3) => self.oauth_issuer(&account.id).map(OAuthIssuer::label).unwrap_or(account.provider.label()),
            None => account.provider.label(),
        }
    }

    /// Reopens the credentials flow for the active account: the Google sign-in, or the
    /// server dialog with the password field focused for IMAP/POP3 accounts.
    pub(crate) fn sign_in_again(&mut self, hint: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.account.id.clone();
        self.sign_in_again_for(&id, hint, window, cx);
    }

    pub(crate) fn sign_in_again_for(&mut self, account: &AccountId, hint: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        match self.accounts.iter().find(|a| &a.id == account).map(|a| a.provider) {
            Some(ProviderKind::Imap) | Some(ProviderKind::Pop3) if self.oauth_issuer(account) == Some(OAuthIssuer::Microsoft) => {
                self.start_microsoft_sign_in_again(account.clone(), window, cx);
            }
            Some(ProviderKind::Imap) | Some(ProviderKind::Pop3) => {
                let kind = self.accounts.iter().find(|a| &a.id == account).map(|a| a.provider).unwrap_or(ProviderKind::Imap);
                self.open_account_setup(kind, SetupMode::UpdatePassword(account.clone()), window, cx);
            }
            _ => self.start_google_sign_in(hint, window, cx),
        }
    }

    /// The provider's name in status lines ("Searching Gmail…").
    pub(crate) fn provider_name(&self, account: &AccountId) -> String {
        match self.accounts.iter().find(|a| &a.id == account).map(|a| a.provider) {
            Some(ProviderKind::Sample) => "the sample server".into(),
            Some(ProviderKind::Gmail) => "Gmail".into(),
            Some(ProviderKind::Imap) => match self.providers.get(account).and_then(|p| p.imap.as_ref()) {
                Some(imap) => imap.servers().incoming.host.clone(),
                None => "the IMAP server".into(),
            },
            _ => "the mail server".into(),
        }
    }

    pub(crate) fn is_syncing_active(&self) -> bool {
        self.syncing.contains_key(&self.account.id)
    }

    // ---------------------------------------------------------------- accounts

    pub(crate) fn switch_account(&mut self, id: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.known_account(&id) else { return };
        if !account.is_offline() {
            self.last_mail_account = Some(account.id.clone());
        }
        if self.composer.is_some() {
            self.close_composer(window, cx);
        }
        self.new_event = None;
        self.cal_desc_cache.borrow_mut().take();
        self.invite_events.clear();
        self.thread_read_receipts.clear();
        let previous_id = self.account.id.clone();
        let previous_contacts = std::mem::take(&mut self.contacts);
        if !previous_contacts.is_empty() && previous_id != account.id {
            self.other_contacts_by_account.insert(previous_id, previous_contacts);
        }
        self.other_contacts_by_account.remove(&account.id);
        self.other_contacts_for_generation.remove(&account.id);
        self.account = account;
        self.load_recent_moves();
        // The account a folder window shows is not the one the app opens with next time, and
        // neither are offline folders.
        if self.folder_owner.is_none() && !self.offline_active() {
            self.save_setting("active_account", &id);
            if self.cal_enabled_accounts.len() <= 1 {
                self.cal_enabled_accounts.clear();
            }
            self.cal_enabled_accounts.insert(id.clone());
            calendar::save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
        }
        self.all_inboxes = false;
        self.view = MailboxView::Kind(LabelKind::Inbox);
        self.filter = ListFilter::All;
        self.set_selected(None);
        self.marked.clear();
        self.outbox_selected = None;
        self.outbox_preview = None;
        self.thread.clear();
        self.expanded.clear();
        self.header_expanded.clear();
        self.local_search_hits = None;
        self.local_search_coverage.clear();
        if !self.search_query.is_empty() {
            self.search_query.clear();
            self.close_search_autocomplete(cx);
            let input = self.search_input.clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.reload(cx);
        self.refresh_other_contacts(cx);
        self.set_selected(self.conversations.first().map(|c| self.row_ref(c)));
        self.marked.clear();
        self.load_thread(cx);
        self.focus_current_module(window, cx);
        if self.module == Module::Calendar { self.ensure_caldav_range(cx); }
        cx.notify();
    }

    pub(crate) fn remove_account(&mut self, id: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.accounts.iter().find(|a| a.id == id).cloned() else { return };
        if !self.removing_accounts.insert(id.clone()) { return; }
        self.bump_provider_generation(&id);
        if let Err(error) = self.store.cancel_caldav_setup(&id) {
            self.removing_accounts.remove(&id);
            crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t stop calendar setup: {error}"));
            return;
        }
        let gmail = self.providers.get(&id).and_then(|p| p.gmail.clone());
        let microsoft = self.providers.get(&id).and_then(|p| p.microsoft.clone());
        let background_id = id.clone();
        crate::ui::toast(window, cx, crate::notify::Level::Info, "Removing account and disconnecting access…");
        cx.spawn_in(window, async move |this, cx| {
            let result = spawn_blocking_io(move || end_session(&account, &background_id, gmail, microsoft))
                .await
                .unwrap_or_else(|| Err("background task cancelled".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.removing_accounts.remove(&id);
                match result {
                    Ok(()) => this.finish_remove_account(id, window, cx),
                    Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Account removal is incomplete: {e}. Reconnect and try again.")),
                }
                cx.notify();
            });
        }).detach();
    }

    /// Signs out of an account without removing it: the Google grant is revoked, every
    /// stored credential is deleted, and downloaded mail stays on this device. The account
    /// then waits in "Sign in again". `expired` is set for the automatic sign-out when a
    /// session ends on its own (see [`overlook_provider::gmail::api::SessionExpiry`]).
    pub(crate) fn sign_out_account(&mut self, id: AccountId, expiry: Option<SessionExpiry>, window: &mut Window, cx: &mut Context<Self>) {
        let expired = expiry.is_some();
        let Some(account) = self.accounts.iter().find(|a| a.id == id).cloned() else { return };
        if account.provider == ProviderKind::Sample || !self.removing_accounts.insert(id.clone()) { return; }
        self.bump_provider_generation(&id);
        let gmail = self.providers.get(&id).and_then(|p| p.gmail.clone());
        let microsoft = self.providers.get(&id).and_then(|p| p.microsoft.clone());
        let background_id = id.clone();
        if !expired {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "Signing out…");
        }
        let reason = match expiry {
            Some(SessionExpiry::Idle) => "session idle limit (90 days) reached",
            Some(SessionExpiry::MaxAge) => "session age limit (180 days) reached",
            None => "user signed out",
        };
        tracing::info!(target: "overlook::signin", account = %id.0, reason, "sign-out started");
        cx.spawn_in(window, async move |this, cx| {
            let result = spawn_blocking_io(move || end_session(&account, &background_id, gmail, microsoft))
                .await
                .unwrap_or_else(|| Err("background task cancelled".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.removing_accounts.remove(&id);
                match result {
                    Ok(()) => {
                        tracing::info!(target: "overlook::signin", account = %id.0, "sign-out complete: grant revoked where the issuer allows, stored credentials deleted");
                        this.bump_provider_generation(&id);
                        this.providers.remove(&id);
                        this.providers_loading.remove(&id);
                        this.syncing.remove(&id);
                        this.next_retry.remove(&id);
                        this.refresh_idle_watchers();
                        let wording = match expiry {
                            Some(SessionExpiry::Idle) => SESSION_IDLE_WORDING,
                            Some(SessionExpiry::MaxAge) => SESSION_AGE_WORDING,
                            None => SIGNED_OUT_WORDING,
                        };
                        this.provider_issues.insert(id.clone(), wording.into());
                        let _ = this.store.set_sync_state(&id, &SyncState::SignInRequired, None);
                        if let Some(account) = this.accounts.iter().find(|a| a.id == id) {
                            let email = account.email.clone();
                            let text = match expiry {
                                Some(SessionExpiry::Idle) => format!("Signed out of {email} after 90 days without use. Sign in again to continue."),
                                Some(SessionExpiry::MaxAge) => format!("Your sign-in for {email} is 180 days old. Sign in again to continue."),
                                None => format!("Signed out of {email}. Downloaded mail stays on this device."),
                            };
                            crate::ui::toast(window, cx, crate::notify::Level::Info, text);
                        }
                        this.refresh_settings_cache();
                        this.reload_mail(cx);
                    }
                    // An automatic sign-out retries on the next sync pass, quietly.
                    Err(e) if expired => tracing::warn!("idle sign-out incomplete: {e}"),
                    Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Sign-out is incomplete: {e}. Reconnect and try again.")),
                }
                cx.notify();
            });
        }).detach();
    }

    /// Signs out connected Gmail and Microsoft sessions that are idle past the limit or past
    /// their maximum age.
    fn expire_idle_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now_ms = now();
        let expired: Vec<(AccountId, SessionExpiry)> = self
            .providers
            .iter()
            .filter_map(|(id, p)| {
                let expiry = match (&p.gmail, &p.microsoft) {
                    (Some(gmail), _) => gmail.session_expiry(now_ms),
                    (None, Some(microsoft)) => microsoft.session_expiry(now_ms),
                    (None, None) => None,
                }?;
                Some((id.clone(), expiry))
            })
            .collect();
        for (id, expiry) in expired {
            self.sign_out_account(id, Some(expiry), window, cx);
        }
    }

    fn finish_remove_account(&mut self, id: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        self.other_indexes.remove(&id);
        self.other_indexes_lru.retain(|existing| existing != &id);
        self.other_contacts_for_generation.remove(&id);
        if self.composer.is_some() {
            self.close_composer(window, cx);
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == id).cloned() else { return };
        if let Err(e) = self.store.delete_account(&id) {
            crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t remove the account: {e}"));
            return;
        }
        self.bump_provider_generation(&id);
        self.providers.remove(&id);
        self.providers_loading.remove(&id);
        self.caldav_syncing.remove(&id);
        self.caldav_next_retry.remove(&id);
        self.caldav_requested.remove(&id);
        self.provider_issues.remove(&id);
        self.syncing.remove(&id);
        self.account_counts.remove(&id);
        self.account_counts_stale.remove(&id);
        self.other_indexes.remove(&id);
        self.other_indexes_lru.retain(|existing| existing != &id);
        self.refresh_idle_watchers();
        self.accounts = self.store.accounts().unwrap_or_default();
        self.refresh_account_metadata();
        self.count_kept_offline_mail();
        crate::ui::toast(window, cx, crate::notify::Level::Info, format!("Removed {} from this device.", account.email));
        match self.accounts.first().map(|a| a.id.clone()) {
            Some(next) => {
                self.cal_enabled_accounts.remove(&id);
                if matches!(
                    &self.cal_color_picker_open,
                    Some(calendar::CalendarColorTarget::Account(acct)) if acct == &id
                ) {
                    self.cal_color_picker_open = None;
                }
                if self.cal_enabled_accounts.is_empty() {
                    self.cal_enabled_accounts.insert(next.clone());
                }
                calendar::save_calendar_enabled_accounts(&self.store, &self.cal_enabled_accounts);
                self.switch_account(next, window, cx);
                // Settings stays open, now on the account that took over.
                if self.settings.is_some() {
                    self.open_settings(SettingsPage::Accounts, window, cx);
                }
            }
            None => {
                // The empty screen replaces everything, Settings included.
                if self.settings.is_some() {
                    self.close_settings(window, cx);
                }
                self.show_no_account(cx);
            }
        }
    }

    /// Leaves the window on the "Add an account" screen once the last account is gone.
    fn show_no_account(&mut self, cx: &mut Context<Self>) {
        self.account = no_account();
        self.all_inboxes = false;
        self.view = MailboxView::Kind(LabelKind::Inbox);
        self.filter = ListFilter::All;
        self.set_selected(None);
        self.marked.clear();
        self.outbox_selected = None;
        self.thread.clear();
        self.expanded.clear();
        self.header_expanded.clear();
        self.mail_index = MailIndex::default();
        self.mail_index_account = None;
        self.reload(cx);
        cx.notify();
    }

    // ---------------------------------------------------------------- updates

    pub(crate) fn check_for_updates(&mut self, manual: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.update.phase == UpdatePhase::Checking || self.update.phase == UpdatePhase::Downloading {
            return;
        }
        self.update.phase = UpdatePhase::Checking;
        self.update.last_check = now();
        self.save_setting("update.last_check", &self.update.last_check);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { updater::check_latest() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.update.phase = UpdatePhase::Idle;
                match result {
                    Ok(release) if updater::is_newer(&release.version, updater::CURRENT_VERSION) => {
                        this.update.last_result = Some(format!("Overlook {} is available.", release.version));
                        this.update.latest = Some(release);
                        if manual {
                            this.update.dismissed = None;
                        }
                    }
                    Ok(release) => {
                        this.update.latest = None;
                        this.update.last_result = Some(format!("You have the latest version ({}).", release.version));
                        if manual {
                            crate::ui::toast(window, cx, crate::notify::Level::Success, format!("You’re up to date. Overlook {} is the latest version.", updater::CURRENT_VERSION));
                        }
                    }
                    Err(e) => {
                        this.update.last_result = Some(format!("Couldn’t check for updates: {e}"));
                        if manual {
                            crate::ui::toast(window, cx, crate::notify::Level::Warning, format!("Couldn’t check for updates: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = &self.update.latest {
            self.update.dismissed = Some(r.version.clone());
            self.save_setting("update.dismissed", &r.version);
        }
        cx.notify();
    }

    pub(crate) fn update_banner_visible(&self) -> bool {
        match &self.update.latest {
            Some(r) => self.update.dismissed.as_deref() != Some(r.version.as_str()) || self.update.phase != UpdatePhase::Idle,
            None => false,
        }
    }

    /// Applies an update on Linux or opens the release page for a Mac download.
    pub(crate) fn start_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(release) = self.update.latest.clone() else { return };
        let install = self.update.install.clone();
        let asset = match &install {
            InstallKind::Pacman => release.package().cloned(),
            InstallKind::Prefix { .. } => release.tarball().cloned(),
            InstallKind::Mac => {
                cx.open_url(&release.html_url);
                return;
            }
            InstallKind::Development | InstallKind::Unknown(_) => None,
        };
        let Some(asset) = asset else {
            self.update.phase = UpdatePhase::Failed(match &install {
                InstallKind::Development => "This is a development build: pull the repository and rebuild.".into(),
                InstallKind::Unknown(p) => format!("Overlook at {} cannot update itself. Run the installer again.", p.display()),
                _ => "This release has no package for your installation. Run the installer again.".into(),
            });
            cx.notify();
            return;
        };
        let progress = Progress::new();
        self.update.progress = Some(progress.clone());
        self.update.phase = UpdatePhase::Downloading;
        cx.notify();
        let dir = updater::cache_dir();
        cx.spawn_in(window, async move |this, cx| {
            // Repaint while the download runs.
            let ticker = {
                let this = this.clone();
                let cx = cx.clone();
                cx.spawn(async move |cx| loop {
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    if this.update(cx, |this, cx| {
                        if this.update.phase == UpdatePhase::Downloading {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    }).unwrap_or(false) == false
                    {
                        break;
                    }
                })
            };
            let result = cx
                .background_spawn(async move {
                    let file = updater::download(&asset, &dir, &progress)?;
                    let expected = updater::expected_sha256(&release, &asset.name)?;
                    let actual = updater::sha256_file(&file)?;
                    if expected != actual {
                        let _ = std::fs::remove_file(&file);
                        return Err("The download did not match its checksum. Nothing was installed.".to_owned());
                    }
                    match &install {
                        InstallKind::Pacman => updater::apply_pacman_update(&file).map(|o| match o {
                            PacmanOutcome::Installed => UpdatePhase::ReadyToRestart,
                            PacmanOutcome::TerminalOpened => UpdatePhase::TerminalOpened,
                        }),
                        InstallKind::Prefix { bin, prefix } => updater::apply_prefix_update(&file, bin, prefix).map(|_| UpdatePhase::ReadyToRestart),
                        _ => Err("unsupported installation".to_owned()),
                    }
                })
                .await;
            drop(ticker);
            let _ = this.update_in(cx, |this, window, cx| {
                this.update.progress = None;
                this.update.phase = match result {
                    Ok(phase) => phase,
                    Err(e) => UpdatePhase::Failed(e),
                };
                if this.update.phase == UpdatePhase::ReadyToRestart {
                    crate::ui::toast(window, cx, crate::notify::Level::Success, "Update installed. Restart Overlook to finish.");
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------ Google sign-in

    pub(crate) fn start_google_sign_in(&mut self, hint: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let forwarded = hint.clone();
        if self.in_main_window(cx, move |this, window, cx| this.start_google_sign_in(forwarded, window, cx)) {
            return;
        }
        if self.signin.is_some() {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "Finish the sign-in that is already open in your browser, or cancel it first.");
            return;
        }
        let config = match google_signin::load_client_config() {
            Ok(c) => c,
            Err(e) => {
                crate::ui::toast(window, cx, crate::notify::Level::Error, e);
                return;
            }
        };
        let pending = match PendingSignIn::start(config, hint.clone()) {
            Ok(p) => p,
            Err(e) => {
                crate::ui::toast(window, cx, crate::notify::Level::Error, e);
                return;
            }
        };
        let url = pending.url.clone();
        self.signin = Some(SignIn { cancel: pending.cancel_handle(), expected: hint, issuer: "Google" });
        cx.open_url(&url);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { pending.wait() }).await;
            let _ = this.update_in(cx, |this, window, cx| this.finish_google_sign_in(result, window, cx));
        })
        .detach();
    }

    pub(crate) fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.signin.take() {
            s.cancel.store(true, Ordering::SeqCst);
        }
        cx.notify();
    }

    fn finish_google_sign_in(&mut self, result: Result<SignInResult, String>, window: &mut Window, cx: &mut Context<Self>) {
        let was_cancelled = self.signin.is_none();
        let expected = self.signin.take().and_then(|s| s.expected);
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                if !was_cancelled {
                    crate::ui::toast(window, cx, crate::notify::Level::Warning, e);
                }
                cx.notify();
                return;
            }
        };
        let email = result.user.email.to_lowercase();
        let mut added = false;
        let account = match self.store.account_by_email(ProviderKind::Gmail, &email) {
            Ok(Some(existing)) => existing,
            _ => {
                added = true;
                let account = Account {
                    id: AccountId(format!("gmail:{email}")),
                    provider: ProviderKind::Gmail,
                    display_name: result.user.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
                        overlook_core::text::capitalize(email.split('@').next().unwrap_or(&email))
                    }),
                    email: email.clone(),
                    created_at: now(),
                };
                if let Err(e) = self.store.upsert_account(&account) {
                    crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save the account: {e}"));
                    return;
                }
                account
            }
        };
        let tokens = result.tokens;
        let bg_account = account.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = spawn_blocking_io(move || {
                credentials::save_tokens(&bg_account.id, &tokens)
                    .map_err(|e| format!("{e} Overlook cannot keep you signed in without it."))?;
                providers::gmail_providers(&bg_account, tokens)
            })
            .await
            .unwrap_or_else(|| Err("Sign-in background task stopped unexpectedly.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                let p = match outcome {
                    Ok(p) => p,
                    Err(e) => {
                        crate::ui::toast(window, cx, crate::notify::Level::Error, e);
                        cx.notify();
                        return;
                    }
                };
                this.accounts = this.store.accounts().unwrap_or_default();
                let still_exists = !this.removing_accounts.contains(&account.id)
                    && this.accounts.iter().any(|a| a.id == account.id);
                if !still_exists {
                    this.providers_loading.remove(&account.id);
                    this.refresh_account_metadata();
                    this.refresh_settings_cache();
                    cx.notify();
                    return;
                }
                this.bump_provider_generation(&account.id);
                this.providers_loading.remove(&account.id);
                this.providers.insert(account.id.clone(), p);
                this.provider_issues.remove(&account.id);
                let _ = this.store.set_sync_state(&account.id, &SyncState::Syncing, None);
                this.refresh_account_metadata();
                this.refresh_settings_cache();
                if let Some(warning) = sign_in_mismatch(expected.as_deref(), &email, added) {
                    tracing::info!(target: "overlook::signin", account = %account.id.0, "signed in to a different Google account than the one being signed in again");
                    crate::ui::toast(window, cx, crate::notify::Level::Warning, warning);
                } else {
                    crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Signed in as {}. Downloading recent mail…", account.email));
                }
                this.switch_account(account.id.clone(), window, cx);
                this.sync_account(account.id, window, cx);
            });
        })
        .detach();
    }

    fn view_title(&self) -> String {
        if self.all_inboxes_active() {
            return "All Inboxes".to_owned();
        }
        match &self.view {
            MailboxView::Kind(kind) => match kind {
                LabelKind::Inbox => "Inbox",
                LabelKind::Starred => "Starred",
                LabelKind::Snoozed => "Snoozed",
                LabelKind::Drafts => "Drafts",
                LabelKind::Sent => "Sent",
                LabelKind::Archive => "Archive",
                LabelKind::Trash => "Trash",
                LabelKind::Spam => "Junk",
                LabelKind::Outbox => "Outbox",
                LabelKind::User => "Label",
                LabelKind::Container => "Folder",
            }
            .to_owned(),
            MailboxView::Label(id) if self.offline_active() => self.labels.iter().find(|l| &l.id == id).map(|l| l.name.rsplit('/').next().unwrap_or(&l.name).to_owned()).unwrap_or_default(),
            MailboxView::Label(id) => self.labels.iter().find(|l| &l.id == id).map(|l| overlook_core::sidebar::folder_title(&l.name).to_owned()).unwrap_or_default(),
        }
    }

    // ------------------------------------------------------------------ loading

    /// Re-reads mail, calendar, contacts, and other-account labels from the local store.
    /// Mail-only actions should call [`Self::reload_mail`] or [`Self::refresh_mail`] instead
    /// so calendar, contacts, and unrelated account labels are not reloaded unnecessarily.
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        crate::watchdog::mark("reload");
        self.reload_mail_inner(true, cx);
        if !self.is_message_window() {
            self.reload_calendar();
        }
        self.reload_contacts();
        self.refresh_settings_cache();
        cx.notify();
    }

    /// Re-reads mail state (index, list, drafts, status, thread, and badge counts) without
    /// reloading calendar, contacts, or all-account labels.
    pub(crate) fn reload_mail(&mut self, cx: &mut Context<Self>) {
        crate::watchdog::mark("reload_mail");
        self.reload_mail_inner(false, cx);
        cx.notify();
    }

    pub(crate) fn mcp_data_changed(
        &mut self,
        changes: std::collections::BTreeMap<(AccountId, crate::mcp::WriteDomain), bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::mcp::WriteDomain;
        tracing::debug!(changes = changes.len(), "reloading views after MCP writes");
        let mail = changes.keys().filter_map(|(account, domain)| (*domain == WriteDomain::Mail).then_some(account));
        let mail: Vec<_> = mail.cloned().collect();
        if !mail.is_empty() {
            self.mark_counts_stale(mail.iter().cloned());
            self.reload_account_labels();
            if mail.contains(&self.account.id) {
                self.reload_mail(cx);
            }
            if self.all_inboxes_active() {
                let active = self.account.id.clone();
                for acct in mail.iter().filter(|a| **a != active) {
                    self.rebuild_other_account_index(acct.clone(), cx);
                }
            }
            self.reload_folder_windows(mail, cx);
        }
        let undo_delay = self.prefs.undo_send_secs;
        for ((account, domain), queued) in changes {
            if account == self.account.id {
                match domain {
                    WriteDomain::Calendar => self.reload_calendar(),
                    WriteDomain::Contacts => self.reload_contacts(),
                    WriteDomain::Mail => {}
                }
            }
            if domain == WriteDomain::Calendar && queued
                && self.store.calendar_connection(&account).ok().flatten().is_some_and(|connection| connection.enabled)
            {
                self.sync_caldav_account(account, true, cx);
                continue;
            }
            if !queued || !self.connected(&account) {
                continue;
            }
            self.sync_account(account.clone(), window, cx);
            if domain == WriteDomain::Mail && undo_delay > 0 {
                cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(Duration::from_millis(u64::from(undo_delay) * 1000 + 300)).await;
                    cx.update(|cx| crate::lifecycle::with_sync_owner(cx, |this, window, cx| {
                        this.sync_account(account, window, cx);
                    }));
                }).detach();
            }
        }
        cx.notify();
    }

    fn reload_mail_inner(&mut self, reload_all_labels: bool, cx: &mut Context<Self>) {
        let acct = self.account.id.clone();
        if self.mail_index_account.as_ref() != Some(&acct) {
            // Another account (or the first load): show its last index if there is one and
            // refresh it in the background; read it here only the first time.
            let previous = std::mem::take(&mut self.mail_index);
            if let Some(old) = self.mail_index_account.take() {
                // Until the background recount lands, the account just left keeps the badges
                // it had a moment ago rather than older ones.
                let mut counts = self.counts.clone();
                counts.insert(MailboxView::Kind(LabelKind::Drafts), self.drafts.len());
                counts.insert(MailboxView::Kind(LabelKind::Outbox), self.outbox.len());
                self.account_counts.insert(old.clone(), counts);
                self.account_counts_stale.insert(old.clone());
                self.cache_other_index(old, previous);
            }
            match self.other_indexes.remove(&acct) {
                Some(index) => {
                    self.other_indexes_lru.retain(|id| id != &acct);
                    self.mail_index = index;
                    self.mail_index_account = Some(acct.clone());
                    self.account_message_count = self.store.message_count(&acct).unwrap_or(0);
                    self.rebuild_mail_index(cx);
                }
                None => {
                    self.mail_index = self.store.mail_index(&acct).unwrap_or_default();
                    self.mail_index_account = Some(acct.clone());
                    self.account_message_count = self.store.message_count(&acct).unwrap_or(0);
                    self.mail_index_generation += 1;
                }
            }
        } else {
            self.rebuild_mail_index(cx);
        }
        if self.all_inboxes_active() {
            self.ensure_all_inboxes_indexes();
            let others: Vec<AccountId> = self.accounts.iter().filter(|a| a.id != acct).map(|a| a.id.clone()).collect();
            for other in others {
                self.rebuild_other_account_index(other, cx);
            }
        }
        self.refresh_mail();
        self.reload_drafts(cx);
        self.status = self.store.account_status(&acct).unwrap_or_default();
        self.queued_downloads = crate::sync::queued_downloads(&self.store, &acct);
        if !self.is_message_window() {
            if reload_all_labels {
                self.reload_account_labels();
            }
            self.refresh_account_counts(cx);
        }
        self.load_thread(cx);
    }

    /// Populates `self.invite_events` for any iCalendar UIDs referenced by the current
    /// conversation list or open thread. Never called from `render()`.
    pub(crate) fn refresh_invite_events(&mut self, clear_existing: bool) {
        if clear_existing {
            self.invite_events.clear();
        }
        let mut needed: HashSet<(AccountId, String)> = HashSet::new();
        for c in &self.conversations {
            if let Some(inv) = &c.invitation {
                needed.insert((c.account_id.clone(), inv.uid.clone()));
            }
        }
        for m in &self.thread {
            if let Some(inv) = &m.invitation {
                needed.insert((m.account_id.clone(), inv.uid.clone()));
            }
        }
        if self.invite_events.len() > 512 {
            self.invite_events.retain(|key, _| needed.contains(key));
        }
        for (acct, uid) in needed {
            if acct.0.is_empty() {
                continue;
            }
            let key = (acct.clone(), uid.clone());
            if !self.invite_events.contains_key(&key) {
                let event = self.store.event_by_ical_uid(&acct, &uid).ok().flatten();
                self.invite_events.insert(key, event);
            }
        }
    }

    /// Rebuilds the conversation list, counts and labels from the in-memory index.
    fn refresh_mail(&mut self) {
        let acct = self.account.id.clone();
        let owner = self.account.email.clone();
        self.labels = self.mail_index.labels().to_vec();
        let focus = self.inbox_focus();
        let searching = self.has_active_search();
        let grouped = self.prefs.group_by_conversation;
        self.conversations = if searching {
            self.search_results()
        } else if self.all_inboxes_active() {
            let inbox = MailboxView::Kind(LabelKind::Inbox);
            let mut per_account = Vec::with_capacity(self.accounts.len());
            for a in &self.accounts {
                let open_sel = self.unread_selection.as_ref().filter(|s| s.account_id == a.id);
                let open = open_sel.map(|s| &s.id);
                let open_msg = open_sel.and_then(|s| s.message_id.as_ref());
                if let Some(idx) = self.index_for(&a.id) {
                    per_account.push(idx.conversations_including_mode(&a.email, &inbox, self.filter, focus, open, open_msg, grouped));
                }
            }
            combine_inbox_conversations(per_account)
        } else {
            let open_sel = self.unread_selection.as_ref().filter(|s| s.account_id == acct);
            let open = open_sel.map(|s| &s.id);
            let open_msg = open_sel.and_then(|s| s.message_id.as_ref());
            self.mail_index.conversations_including_mode(&owner, &self.view, self.filter, focus, open, open_msg, grouped)
        };
        self.rows_unread.set(self.conversations.iter().filter(|c| c.is_unread()).count());
        self.list_data_generation += 1;
        // Search coverage uses the cached local coverage sentence while searching (no SQLite scan here).
        self.search_coverage = if searching {
            if self.all_inboxes_active() {
                self.local_search_coverage.clone()
            } else {
                self.search_coverage_line(&acct)
            }
        } else {
            String::new()
        };
        self.counts = sidebar_counts(&self.mail_index, &owner, self.focused_enabled, grouped);
        self.other_unread = if self.focused_enabled {
            if self.all_inboxes_active() {
                let inbox = MailboxView::Kind(LabelKind::Inbox);
                self.accounts
                    .iter()
                    .filter_map(|a| self.index_for(&a.id).map(|idx| idx.view_count_mode(&a.email, &inbox, Some(FocusTab::Other), grouped)))
                    .sum()
            } else {
                self.mail_index.view_count_mode(&owner, &MailboxView::Kind(LabelKind::Inbox), Some(FocusTab::Other), grouped)
            }
        } else {
            0
        };
        self.refresh_invite_events(false);
        if !self.marked.is_empty() {
            let shown: HashSet<ConversationRef> = self.conversations.iter().map(|c| self.row_ref(c)).collect();
            self.marked.retain(|id| shown.contains(id));
        }
        if let Some(sel) = self.selected.clone() {
            let row = self.conversations.iter().find(|c| self.row_ref(c) == sel);
            if row.is_none_or(ConversationSummary::is_unread) {
                self.unread_selection = None;
            }
            if row.is_none() && !searching {
                let remaining = self.message_ids_in(&sel);
                if email_modal::keep_modal_selection_after_refresh(self.is_message_window(), remaining.len()) {
                    // Stay on the open conversation in a standalone message window after
                    // mailbox actions (archive, trash, folder move, filter change) until
                    // closed or sent.
                    let remaining: HashSet<MessageId> = remaining.into_iter().collect();
                    self.thread.retain(|m| remaining.contains(&m.id));
                } else {
                    // The selected conversation left this view (archived, trashed, filtered)
                    // or was permanently deleted while open in a message window.
                    self.set_selected(None);
                    self.marked.clear();
                    self.thread.clear();
                }
            }
        }
    }

    /// Saves a setting on the background writer: the UI never waits for the disk.
    pub(crate) fn save_setting<T: serde::Serialize>(&self, key: &str, value: &T) {
        let value = match serde_json::to_value(value) {
            Ok(v) => v,
            Err(e) => return tracing::warn!("could not encode setting {key}: {e}"),
        };
        let (store, key) = (self.store.clone(), key.to_owned());
        crate::persist::later(move || {
            if let Err(e) = store.set_setting(&key, &value) {
                tracing::warn!("could not save setting {key}: {e}");
            }
        });
    }

    /// Takes a freshly read index and announces mail that arrived since the last one.
    fn replace_mail_index(&mut self, index: MailIndex) {
        let previous = std::mem::replace(&mut self.mail_index, index);
        // The first index of a session has nothing to compare against.
        if previous.labels().is_empty() {
            return;
        }
        let owner = self.account.email.clone();
        let fresh = new_inbox_mail(&previous, &self.mail_index, &owner, self.prefs.new_mail_notifications, self.focused_enabled, self.session_started);
        match fresh.as_slice() {
            [] => {}
            [one] => crate::notify::desktop(crate::notify::Level::Mail, one.from.display_name(), one.subject.clone()),
            many => {
                let senders: Vec<String> = many.iter().map(|m| m.from.display_name()).take(3).collect();
                crate::notify::desktop(crate::notify::Level::Mail, format!("{} new messages", many.len()), format!("From {}", senders.join(", ")));
            }
        }
    }

    /// Reads a fresh index on a background thread and shows it, unless a local change
    /// arrived meanwhile (the write that follows it rebuilds the index again).
    fn rebuild_mail_index(&mut self, cx: &mut Context<Self>) {
        self.mail_index_generation += 1;
        let generation = self.mail_index_generation;
        let store = self.store.clone();
        let acct = self.account.id.clone();
        cx.spawn(async move |this, cx| {
            let (index, count) = cx.background_spawn({
                let acct = acct.clone();
                async move { (store.mail_index(&acct), store.message_count(&acct).unwrap_or(0)) }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                let current = this.mail_index_generation == generation && this.account.id == acct && this.local_writes.lock().unwrap().is_empty() && this.local_in_flight.is_empty();
                if let (true, Ok(index)) = (current, index) {
                    this.account_message_count = count;
                    this.replace_mail_index(index);
                    this.refresh_mail();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn reload_drafts(&mut self, cx: &mut Context<Self>) {
        let acct = self.account.id.clone();
        self.drafts = self.store.drafts(&acct, false).unwrap_or_default();
        self.outbox = self.store.drafts(&acct, true).unwrap_or_default();
        self.list_data_generation += 1;
        if let Some(sel) = &self.outbox_selected {
            if !self.outbox.iter().any(|d| &d.id == sel) {
                self.outbox_selected = None;
                self.outbox_preview = None;
            }
        }
        if self.outbox_selected.is_some() {
            self.prepare_outbox_preview(cx);
        }
    }

    fn load_thread(&mut self, cx: &mut Context<Self>) {
        let (thread_acct, thread) = match &self.selected {
            Some(sel) => {
                let msgs = if let Some(msg_id) = &sel.message_id {
                    self.store.message(msg_id).ok().flatten().into_iter().collect()
                } else {
                    self.store.messages_in_conversation(&sel.account_id, &sel.id).unwrap_or_default()
                };
                (Some(sel.account_id.clone()), msgs)
            }
            None => (None, Vec::new()),
        };
        let history_changed = thread.len() != self.thread.len() || thread.iter().zip(&self.thread).any(|(a, b)| a.id != b.id || a.subject != b.subject || a.body != b.body);
        self.thread = thread;
        if let Some(acct) = thread_acct {
            let unwritten = self.unwritten_changes_for(&acct);
            self.apply_to_thread_for(&acct, &unwritten);
        }
        if history_changed {
            self.thread_revision = self.thread_revision.wrapping_add(1);
            self.plain_text_html_cache.borrow_mut().clear();
            self.prepare_thread_history(cx);
        }
        self.refresh_invite_events(false);
        self.refresh_thread_read_receipts();
        self.refresh_attachment_presence(cx);
        self.prepare_inline_images(cx);
    }

    /// Populates `self.thread_read_receipts` for outgoing messages in the open thread whose
    /// RFC 5322 `Message-ID` matches incoming RFC 8098 MDN receipts in the same account.
    fn refresh_thread_read_receipts(&mut self) {
        self.thread_read_receipts.clear();
        for m in &self.thread {
            if !m.is_outgoing {
                continue;
            }
            let Some(rfc_id) = m.rfc_message_id.as_deref() else { continue };
            if let Ok(receipts) = self.store.read_receipts_for_message(&m.account_id, rfc_id) {
                if !receipts.is_empty() {
                    self.thread_read_receipts.insert(m.id.clone(), receipts);
                }
            }
        }
    }

    /// Checks on-disk presence for attachments in the open thread off the UI thread so
    /// `render_attachment` / `attachment_card` never call `Path::exists()` per frame.
    fn refresh_attachment_presence(&mut self, cx: &mut Context<Self>) {
        self.attachment_presence_gen = self.attachment_presence_gen.wrapping_add(1);
        let gen = self.attachment_presence_gen;
        let checks: Vec<(AttachmentId, PathBuf)> = self
            .thread
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter_map(|a| a.local_path.as_deref().map(|p| (a.id.clone(), PathBuf::from(p))))
            .collect();
        self.downloaded_attachments.retain(|id| checks.iter().any(|(cid, _)| cid == id));
        if checks.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let present: HashSet<AttachmentId> = cx
                .background_spawn(async move {
                    checks
                        .into_iter()
                        .filter(|(_, p)| p.exists())
                        .map(|(id, _)| id)
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.attachment_presence_gen == gen && this.downloaded_attachments != present {
                    this.downloaded_attachments = present;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// What opening a conversation needs from the server: bodies not downloaded yet (mail
    /// listed by its headers during a catch-up), then inline images.
    fn fetch_conversation_extras(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch_missing_bodies(window, cx);
        self.fetch_inline_images(window, cx);
    }

    /// Downloads the bodies the open conversation lacks right away, ahead of the download
    /// queue, which skips them once they are here. The window never edits the queues: a
    /// sync may be saving them at the same moment.
    fn fetch_missing_bodies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread_acct_id) = self.thread.first().map(|m| m.account_id.clone()) else { return };
        let missing: Vec<(MessageId, ProviderId)> = self
            .thread
            .iter()
            .filter(|m| !m.body.is_cached() && m.account_id == thread_acct_id && !self.bodies_loading.contains(&m.id))
            .filter_map(|m| Some((m.id.clone(), m.provider_id.clone()?)))
            .collect();
        if missing.is_empty() {
            return;
        }
        let Some(account) = self.known_account(&thread_acct_id) else { return };
        let Some(provider) = self.providers.get(&thread_acct_id).map(|p| p.mail.clone()) else { return };
        let store = self.store.clone();
        let labels = self.labels_for_account(&thread_acct_id).to_vec();
        let ids: Vec<MessageId> = missing.iter().map(|(id, _)| id.clone()).collect();
        let pids: Vec<ProviderId> = missing.into_iter().map(|(_, pid)| pid).collect();
        self.bodies_loading.extend(ids.iter().cloned());
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = spawn_blocking_async(async move {
                let mut messages = provider.fetch_messages(&account, &pids, &labels).await?;
                crate::sync::reconcile_incoming(&store, &account.id, &mut messages, &mut Vec::new());
                let protected = store.pending_message_ids(&account.id).unwrap_or_default();
                // The download queue skips it now that its body is here.
                store.merge_remote_messages(&messages, &protected).map_err(|e| overlook_provider::ProviderError::Temporary(e.to_string()))
            })
            .await
            .unwrap_or_else(|| Err(overlook_provider::ProviderError::Temporary("download cancelled".into())));
            let _ = this.update_in(cx, |this, window, cx| {
                for id in &ids {
                    this.bodies_loading.remove(id);
                }
                if let Err(e) = result {
                    tracing::warn!("could not download an opened message: {e}");
                }
                this.load_thread(cx);
                this.fetch_inline_images(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads the inline images of the open conversation that are not cached yet.
    fn fetch_inline_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const INLINE_LIMIT: u64 = 4 * 1024 * 1024;
        // Inline images the body references, and attached images for their thumbnails.
        let candidates: Vec<Attachment> = self
            .thread
            .iter()
            .flat_map(|m| {
                let has_cid = m.body.html.as_deref().is_some_and(|h| h.contains("cid:"));
                m.attachments.iter().filter(move |a| (has_cid && a.is_inline_image()) || a.is_image() || a.is_pdf()).cloned()
            })
            .filter(|a| a.size_bytes <= if a.is_pdf() { 2 * INLINE_LIMIT } else { INLINE_LIMIT } && a.provider_id.is_some())
            .filter(|a| !self.downloaded_attachments.contains(&a.id))
            .collect();
        let mut to_verify = Vec::new();
        for att in candidates {
            if att.local_path.is_none() {
                self.download_attachment(att, AfterDownload::Inline, window, cx);
            } else {
                to_verify.push(att);
            }
        }
        if !to_verify.is_empty() {
            let thread_acct = self.thread.first().map(|m| m.account_id.clone()).unwrap_or_else(|| self.account.id.clone());
            let thread_rev = self.thread_revision;
            cx.spawn_in(window, async move |this, cx| {
                let (present, missing): (Vec<AttachmentId>, Vec<Attachment>) = cx
                    .background_spawn(async move {
                        let mut present = Vec::new();
                        let mut missing = Vec::new();
                        for att in to_verify {
                            if att.local_path.as_deref().map(PathBuf::from).is_some_and(|p| p.exists()) {
                                present.push(att.id);
                            } else {
                                missing.push(att);
                            }
                        }
                        (present, missing)
                    })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    let current_acct = this.thread.first().map(|m| &m.account_id).unwrap_or(&this.account.id);
                    if *current_acct != thread_acct || this.thread_revision != thread_rev {
                        return;
                    }
                    let mut changed = false;
                    for id in present {
                        if this.downloaded_attachments.insert(id) {
                            changed = true;
                        }
                    }
                    for att in missing {
                        this.download_attachment(att, AfterDownload::Inline, window, cx);
                    }
                    if changed {
                        this.prepare_pdf_thumbnails(window, cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.prepare_pdf_thumbnails(window, cx);
    }

    fn search_results(&self) -> Vec<ConversationSummary> {
        let Some((gen, hits_by_account)) = &self.local_search_hits else {
            return Vec::new();
        };
        if *gen != self.search_generation {
            return self.conversations.clone();
        }
        let grouped = self.prefs.group_by_conversation;
        if self.all_inboxes_active() {
            let mut per_account = Vec::with_capacity(self.accounts.len());
            for a in &self.accounts {
                let Some(hit_set) = hits_by_account.get(&a.id).filter(|s| !s.is_empty()) else { continue };
                let Some(idx) = self.index_for(&a.id) else { continue };
                let open_sel = self.unread_selection.as_ref().filter(|s| s.account_id == a.id);
                let open = open_sel.map(|s| &s.id);
                let open_msg = open_sel.and_then(|s| s.message_id.as_ref());
                per_account.push(idx.conversations_matching_including_mode(hit_set, &a.email, self.filter, open, open_msg, grouped));
            }
            combine_inbox_conversations(per_account)
        } else {
            let Some(hit_set) = hits_by_account.get(&self.account.id) else { return Vec::new() };
            let open_sel = self.unread_selection.as_ref().filter(|s| s.account_id == self.account.id);
            let open = open_sel.map(|s| &s.id);
            let open_msg = open_sel.and_then(|s| s.message_id.as_ref());
            self.mail_index.conversations_matching_including_mode(hit_set, &self.account.email, self.filter, open, open_msg, grouped)
        }
    }

    /// The Focused/Other split applies only to the Inbox when the feature is on.
    pub(crate) fn inbox_focus(&self) -> Option<FocusTab> {
        (self.focused_enabled && (self.all_inboxes_active() || self.view == MailboxView::Kind(LabelKind::Inbox))).then_some(self.inbox_tab)
    }

    pub(crate) fn set_inbox_tab(&mut self, tab: FocusTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.inbox_tab != tab {
            self.unread_selection = None;
        }
        self.inbox_tab = tab;
        self.refresh_mail();
        if !self.conversations.iter().any(|c| Some(self.row_ref(c)) == self.selected) {
            self.set_selected(self.conversations.first().map(|c| self.row_ref(c)));
            self.marked.clear();
            self.expanded.clear();
            self.header_expanded.clear();
            self.load_thread(cx);
        }
        self.list_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_focused_inbox(&mut self, cx: &mut Context<Self>) {
        self.unread_selection = None;
        self.focused_enabled = !self.focused_enabled;
        self.save_setting("focused_inbox", &self.focused_enabled);
        self.inbox_tab = FocusTab::Focused;
        self.mark_all_counts_stale();
        self.reload_mail(cx);
        self.share_focused_inbox(cx);
    }

    /// Moves the selected conversation to Focused or Other. With `always`, future mail from
    /// the sender follows too.
    pub(crate) fn move_focus(&mut self, focused: bool, always: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(conversation) = self.selected.clone() {
            self.move_conversation_focus(&conversation, focused, always, window, cx);
        }
    }

    fn move_conversation_focus(
        &mut self,
        conversation: &ConversationRef,
        focused: bool,
        always: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let acct = conversation.account_id.clone();
        let ids = self.message_ids_in(conversation);
        if ids.is_empty() {
            return;
        }
        let view = if self.all_inboxes_active() { MailboxView::Kind(LabelKind::Inbox) } else { self.view.clone() };
        let sender = if always {
            if let Some(mid) = &conversation.message_id {
                self.index_for(&acct)
                    .and_then(|idx| idx.message(mid))
                    .filter(|m| !m.is_outgoing)
                    .map(|m| m.from.clone())
            } else {
                self.index_for(&acct).and_then(|idx| idx.focus_sender(&conversation.id, &view).cloned())
            }
        } else {
            None
        };
        let next = self.neighbour_after_removal_of(std::slice::from_ref(conversation));
        if let Some(idx) = self.index_for_mut(&acct) {
            idx.set_focus_override(&ids, Some(focused));
            if let Some(sender) = &sender {
                idx.set_focus_rule(&sender.email, Some(focused));
            }
        }
        self.queue_local_write(acct.clone(), LocalWrite::MoveFocus {
            ids,
            focused,
            sender: sender.as_ref().map(|sender| sender.email.clone()),
        });
        self.mail_index_generation += 1;
        self.mark_counts_stale([acct]);
        self.write_local_changes(window, cx);
        let target = if focused { "Focused" } else { "Other" };
        let text = match sender {
            Some(s) => format!("Moved to {target}. Messages from {} will go to {target}.", s.display_name()),
            None => format!("Moved to {target}."),
        };
        self.refresh_mail();
        self.select_after_removal(next, window, cx);
        crate::ui::toast(window, cx, crate::notify::Level::Info, text);
    }

    // -------------------------------------------------------------- attachments

    pub(crate) fn open_attachment(&mut self, attachment: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        let downloaded = attachment.local_path.as_deref().map(PathBuf::from).filter(|p| p.exists());
        if attachment.is_image() || (attachment.is_pdf() && crate::pdf_preview::available()) {
            match downloaded {
                Some(_) => self.show_quick_look(attachment, window, cx),
                None => self.download_attachment(attachment, AfterDownload::QuickLook, window, cx),
            }
            return;
        }
        if attachment.is_pdf() && downloaded.is_some() {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "Install poppler (pdftoppm) to preview PDFs inside Overlook.");
        }
        if let Some(path) = downloaded {
            open_received_attachment(&path, &attachment.filename, window, cx);
            return;
        }
        self.download_attachment(attachment, AfterDownload::Open, window, cx);
    }

    /// Opens the quick look for a downloaded image or PDF; PDF pages render in the background.
    fn show_quick_look(&mut self, attachment: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = attachment.local_path.as_deref().map(PathBuf::from) else { return };
        if attachment.is_image() {
            self.quick_look = Some(QuickLook { attachment, pages: vec![path], rendering: false, error: None });
            cx.notify();
            return;
        }
        let id = attachment.id.clone();
        self.quick_look = Some(QuickLook { attachment, pages: Vec::new(), rendering: true, error: None });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = spawn_blocking_io(move || crate::pdf_preview::render_pages(&path))
                .await
                .unwrap_or_else(|| Err(std::io::Error::other("PDF renderer stopped unexpectedly.")));
            let _ = this.update(cx, |this, cx| {
                if let Some(ql) = this.quick_look.as_mut().filter(|q| q.attachment.id == id) {
                    ql.rendering = false;
                    match result {
                        Ok(pages) if !pages.is_empty() => ql.pages = pages,
                        Ok(_) => ql.error = Some("This PDF has no pages that could be rendered.".into()),
                        Err(e) => ql.error = Some(format!("Couldn’t render the PDF: {e}")),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Renders first-page thumbnails for downloaded PDFs in the open conversation.
    pub(crate) fn prepare_pdf_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !crate::pdf_preview::available() {
            return;
        }
        let wanted: Vec<(AttachmentId, PathBuf)> = self
            .thread
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter(|a| a.is_pdf() && !self.pdf_thumbs.contains_key(&a.id) && !self.pdf_thumbs_pending.contains(&a.id))
            .filter_map(|a| {
                self.downloaded_attachments
                    .contains(&a.id)
                    .then(|| a.local_path.as_deref().map(|p| (a.id.clone(), PathBuf::from(p))))
                    .flatten()
            })
            .collect();
        for (id, path) in wanted {
            self.pdf_thumbs_pending.insert(id.clone());
            cx.spawn_in(window, async move |this, cx| {
                let result = spawn_blocking_io(move || crate::pdf_preview::render_thumbnail(&path))
                    .await
                    .unwrap_or_else(|| Err(std::io::Error::other("PDF renderer stopped unexpectedly.")));
                let _ = this.update(cx, |this, cx| {
                    this.pdf_thumbs_pending.remove(&id);
                    if let Ok(thumb) = result {
                        this.insert_pdf_thumb(id, thumb);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The original message bytes, from the provider when it has them.
    fn with_raw_message(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, Vec<u8>, &mut Window, &mut Context<Self>) + 'static) {
        let provider = self.providers.get(&self.account.id).map(|p| p.mail.clone());
        let account = self.account.clone();
        cx.spawn_in(window, async move |this, cx| {
            let fallback = overlook_provider::message_to_raw(&message);
            let bytes = match provider {
                Some(p) => spawn_blocking_async(async move { p.fetch_raw(&account, &message).await })
                    .await
                    .and_then(Result::ok)
                    .unwrap_or(fallback),
                None => fallback,
            };
            let _ = this.update_in(cx, |this, window, cx| then(this, bytes, window, cx));
        })
        .detach();
    }

    fn safe_file_stem(subject: &str) -> String {
        let stem: String = subject.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { ' ' }).collect();
        let stem = stem.split_whitespace().collect::<Vec<_>>().join(" ");
        if stem.is_empty() { "message".to_owned() } else { stem.chars().take(80).collect() }
    }

    pub(crate) fn save_message_eml(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        let downloads = directories::UserDirs::new().and_then(|u| u.download_dir().map(|p| p.to_path_buf())).unwrap_or_else(|| PathBuf::from("."));
        let name = format!("{}.eml", Self::safe_file_stem(&message.subject));
        let receiver = cx.prompt_for_new_path(&downloads, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(target))) = receiver.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                this.with_raw_message(message, window, cx, move |_this, bytes, window, cx| {
                    let shown = target.clone();
                    cx.spawn_in(window, async move |_, cx| {
                        let written = spawn_blocking_io(move || std::fs::write(&target, &bytes))
                            .await
                            .unwrap_or_else(|| Err(std::io::Error::other("write cancelled")));
                        let _ = cx.update(|window, cx| match written {
                            Ok(()) => crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Saved to {}", shown.display())),
                            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save the message: {e}")),
                        });
                    })
                    .detach();
                });
            });
        })
        .detach();
    }

    pub(crate) fn view_message_source(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        let dir = crate::updater::cache_dir().join("source");
        let path = dir.join(format!("{}.eml", message.id.as_str().replace([':', '/'], "_")));
        self.with_raw_message(message, window, cx, move |_this, bytes, window, cx| {
            let open_path = path.clone();
            cx.spawn_in(window, async move |_, cx| {
                let written = spawn_blocking_io(move || write_file_atomic(&dir, &path, &bytes))
                    .await
                    .unwrap_or_else(|| Err(std::io::Error::other("write cancelled")));
                let _ = cx.update(|window, cx| match written {
                    Ok(()) => cx.open_with_system(&open_path),
                    Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t write the source: {e}")),
                });
            })
            .detach();
        });
    }

    /// Writes a printable page for the message off the UI thread and opens it in the browser, which prints.
    pub(crate) fn print_message(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        use overlook_core::sanitize::{clean_only, escape_html, text_to_html, RemoteContent};
        let allow_remote = self.remote_allowed.contains(&message.id) || self.prefs.remote_images == RemoteImages::Allow;
        let time_zone = self.time_zone.clone();
        cx.spawn_in(window, async move |_, cx| {
            let result = spawn_blocking_io(move || {
                let policy = if allow_remote { RemoteContent::Allowed } else { RemoteContent::Blocked };
                let body = match (&message.body.html, &message.body.text) {
                    // Printing includes all visible history, not just the unfolded reader body.
                    (Some(h), _) => clean_only(h, policy),
                    (None, Some(t)) => text_to_html(t),
                    (None, None) => String::new(),
                };
                let body = reader::resolve_inline_images_blocking(&message, body);
                let to = message.to.iter().map(Address::to_header).collect::<Vec<_>>().join(", ");
                let page = format!(
                    "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{subject}</title><style>body{{font:15px/1.5 -apple-system,Segoe UI,Inter,sans-serif;color:#111;max-width:760px;margin:40px auto;padding:0 24px}}.h{{border-bottom:1px solid #ccc;padding-bottom:12px;margin-bottom:20px;font-size:13px;color:#444}}.h b{{color:#111}}h1{{font-size:22px;margin:0 0 12px}}blockquote{{margin:0 0 0 .8ex;border-left:2px solid #ccc;padding-left:1ex;color:#555}}table{{border-collapse:collapse}}td,th{{border:1px solid #ddd;padding:4px 8px}}@media print{{body{{margin:0}}}}</style></head><body><h1>{subject}</h1><div class=\"h\"><div><b>From:</b> {from}</div><div><b>To:</b> {to}</div><div><b>Date:</b> {date}</div></div>{body}<script>window.print()</script></body></html>",
                    subject = escape_html(&message.subject),
                    from = escape_html(&message.from.to_header()),
                    to = escape_html(&to),
                    date = escape_html(&overlook_core::time::format_full(message.date, &time_zone)),
                );
                let dir = crate::updater::cache_dir().join("print");
                let path = dir.join(format!("{}.html", message.id.as_str().replace([':', '/'], "_")));
                write_file_atomic(&dir, &path, page.as_bytes())?;
                Ok::<PathBuf, std::io::Error>(path)
            })
            .await
            .unwrap_or_else(|| Err(std::io::Error::other("print preparation cancelled")));
            let _ = cx.update(|window, cx| match result {
                Ok(path) => cx.open_with_system(&path),
                Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t prepare the page: {e}")),
            });
        })
        .detach();
    }

    pub(crate) fn save_attachment(&mut self, attachment: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        let downloads = self
            .prefs
            .attachments_dir
            .as_deref()
            .map(|d| PathBuf::from(shellexpand_home(d)))
            .filter(|d| d.is_dir())
            .or_else(|| directories::UserDirs::new().and_then(|u| u.download_dir().map(|p| p.to_path_buf())))
            .unwrap_or_else(|| PathBuf::from("."));
        let receiver = cx.prompt_for_new_path(&downloads, Some(&attachment.filename));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(target))) = receiver.await else { return };
            let local_check = attachment.local_path.as_deref().map(PathBuf::from);
            let existing = match local_check {
                Some(p) => spawn_blocking_io(move || p.exists().then_some(p)).await.flatten(),
                None => None,
            };
            let _ = this.update_in(cx, |this, window, cx| match existing {
                Some(local) => this.finish_save(&local, &target, window, cx),
                None => this.download_attachment(attachment.clone(), AfterDownload::SaveTo(target), window, cx),
            });
        })
        .detach();
    }

    /// Saves every file of a message into one folder the person picks. Files already on
    /// this device are copied off the UI thread; the rest download into it, each saying so
    /// when done. A name already in the folder gets a number rather than being replaced.
    pub(crate) fn save_all_attachments(&mut self, attachments: Vec<Attachment>, window: &mut Window, cx: &mut Context<Self>) {
        if attachments.is_empty() {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Save here".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            let shown_dir = dir.clone();
            let result = spawn_blocking_io(move || {
                let mut taken = HashSet::new();
                let mut copied = 0usize;
                let mut failed = Vec::new();
                let mut to_download = Vec::new();
                for attachment in attachments {
                    let target = free_file_name(&dir, &attachment.filename, &mut taken);
                    match attachment.local_path.as_deref().map(PathBuf::from).filter(|p| p.exists()) {
                        Some(local) => match std::fs::copy(&local, &target) {
                            Ok(_) => copied += 1,
                            Err(e) => failed.push(format!("{}: {e}", attachment.filename)),
                        },
                        None => to_download.push((attachment, target)),
                    }
                }
                (copied, failed, to_download)
            })
            .await;
            let Some((copied, failed, to_download)) = result else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                for (attachment, target) in to_download {
                    this.download_attachment(attachment, AfterDownload::SaveTo(target), window, cx);
                }
                if copied > 0 {
                    let files = if copied == 1 { "1 file".to_owned() } else { format!("{copied} files") };
                    crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Saved {files} to {}", shown_dir.display()));
                }
                if !failed.is_empty() {
                    crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save {}", failed.join("; ")));
                }
            });
        })
        .detach();
    }

    fn finish_save(&mut self, local: &std::path::Path, target: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        let local = local.to_path_buf();
        let target = target.to_path_buf();
        let shown = target.clone();
        cx.spawn_in(window, async move |_, cx| {
            let result = spawn_blocking_io(move || std::fs::copy(&local, &target))
                .await
                .unwrap_or_else(|| Err(std::io::Error::other("copy cancelled")));
            let _ = cx.update(|window, cx| match result {
                Ok(_) => crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Saved to {}", shown.display())),
                Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save the file: {e}")),
            });
        })
        .detach();
    }

    fn download_attachment(&mut self, attachment: Attachment, after: AfterDownload, window: &mut Window, cx: &mut Context<Self>) {
        if self.downloading.contains(&attachment.id) {
            return;
        }
        let Some(message) = self.store.message(&attachment.message_id).ok().flatten() else { return };
        let msg_account = message.account_id.clone();
        let Some(account) = self.known_account(&msg_account) else { return };
        let Some(provider) = self.providers.get(&msg_account).map(|p| p.mail.clone()) else {
            crate::ui::toast(window, cx, crate::notify::Level::Warning, "Sign in again to download attachments.");
            return;
        };
        let origin_selected = self.selected.clone();
        let origin_module = self.module;
        let origin_message_id = attachment.message_id.clone();
        let (dir, dest) = self.attachment_path(&account.id, &attachment);
        self.downloading.insert(attachment.id.clone());
        cx.notify();
        let att = attachment.clone();
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = spawn_blocking_async(async move {
                let bytes = provider.fetch_attachment(&account, &message, &att).await?;
                write_file_atomic(&dir, &dest, &bytes).map_err(|e| overlook_provider::ProviderError::Rejected(e.to_string()))?;
                // Recorded here, off the UI thread, before the reader reloads the thread.
                let _ = store.set_attachment_local_path(&att.id, Some(&dest.to_string_lossy()));
                Ok::<PathBuf, overlook_provider::ProviderError>(dest)
            })
            .await
            .unwrap_or_else(|| Err(overlook_provider::ProviderError::Temporary("download cancelled".into())));
            let _ = this.update_in(cx, |this, window, cx| {
                this.downloading.remove(&attachment.id);
                match result {
                    Ok(path) => {
                        this.downloaded_attachments.insert(attachment.id.clone());
                        this.inline_images.remove(&attachment.id);
                        let still_viewing = this.module == origin_module
                            && this.selected == origin_selected
                            && this.thread.iter().any(|m| m.id == origin_message_id);
                        if this.thread.iter().any(|m| m.id == origin_message_id) {
                            this.load_thread(cx);
                        }
                        match after {
                            AfterDownload::Open if still_viewing => open_received_attachment(&path, &attachment.filename, window, cx),
                            AfterDownload::Open => {}
                            AfterDownload::SaveTo(target) => this.finish_save(&path, &target, window, cx),
                            AfterDownload::QuickLook if still_viewing => {
                                let mut a = attachment.clone();
                                a.local_path = Some(path.to_string_lossy().into_owned());
                                this.show_quick_look(a, window, cx);
                            }
                            AfterDownload::QuickLook => {}
                            AfterDownload::Inline => this.prepare_pdf_thumbnails(window, cx),
                        }
                    }
                    Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t download {}: {e}", attachment.filename)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Where a downloaded attachment lives: one folder per account, message, and sanitized attachment id
    /// so two attachments with the same filename never overwrite each other.
    fn attachment_path(&self, account: &AccountId, attachment: &Attachment) -> (PathBuf, PathBuf) {
        let safe_name: String = attachment.filename.chars().map(|c| if matches!(c, '/' | '\\' | '\0') { '_' } else { c }).collect();
        let safe_id: String = attachment.id.as_str().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).collect();
        let safe_id = if safe_id.is_empty() { "att".to_owned() } else { safe_id };
        let dir = self
            .attachments_dir
            .join(account.as_str().replace([':', '/'], "_"))
            .join(attachment.message_id.as_str().replace([':', '/'], "_"))
            .join(safe_id);
        let dest = dir.join(if safe_name.trim().is_empty() || safe_name.starts_with('.') { format!("attachment{}", safe_name) } else { safe_name });
        (dir, dest)
    }

    /// Downloads, one at a time in list order, the images and PDFs the reader would fetch
    /// when a message opens: Inbox conversations first, then unread mail elsewhere. They
    /// come from the user's own mail provider; nothing else is contacted.
    fn prefetch_attachments(&mut self, cx: &mut Context<Self>) {
        const INLINE_LIMIT: u64 = 4 * 1024 * 1024;
        const MESSAGES: usize = 80;
        if self.prefetching {
            return;
        }
        let Some(provider) = self.providers.get(&self.account.id).map(|p| p.mail.clone()) else { return };
        let owner = self.account.email.clone();
        let mut convs = self.mail_index.conversations(&owner, &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None);
        let unread = self.mail_index.conversations(&owner, &MailboxView::Kind(LabelKind::Archive), ListFilter::Unread, None);
        convs.extend(unread);
        let mut candidates: Vec<(Attachment, PathBuf, PathBuf)> = Vec::new();
        for c in convs.iter().take(MESSAGES) {
            for id in self.mail_index.message_ids_in(&c.id) {
                let Some(m) = self.mail_index.message(&id) else { continue };
                for a in &m.attachments {
                    let wanted_kind = a.is_inline_image() || a.is_image() || a.is_pdf();
                    let small = a.size_bytes <= if a.is_pdf() { 2 * INLINE_LIMIT } else { INLINE_LIMIT };
                    if wanted_kind && small && a.provider_id.is_some() && !self.downloading.contains(&a.id) {
                        let (dir, dest) = self.attachment_path(&self.account.id, a);
                        candidates.push((a.clone(), dir, dest));
                    }
                }
            }
        }
        if candidates.is_empty() {
            return;
        }
        self.prefetching = true;
        let store = self.store.clone();
        let account = self.account.clone();
        cx.spawn(async move |this, cx| {
            let fetched = spawn_blocking_async(async move {
                let mut fetched = Vec::new();
                for (att, dir, dest) in candidates {
                    if att.local_path.as_deref().map(PathBuf::from).is_some_and(|p| p.exists()) {
                        continue;
                    }
                    let Some(message) = store.message(&att.message_id).ok().flatten() else { continue };
                    let Ok(bytes) = provider.fetch_attachment(&account, &message, &att).await else {
                        // Offline or rate limited: stop and try again after the next sync.
                        break;
                    };
                    if write_file_atomic(&dir, &dest, &bytes).is_ok() {
                        let _ = store.set_attachment_local_path(&att.id, Some(&dest.to_string_lossy()));
                        fetched.push(att.id);
                    }
                }
                fetched
            })
            .await
            .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.prefetching = false;
                if !fetched.is_empty() {
                    for id in fetched {
                        this.downloaded_attachments.insert(id.clone());
                        this.inline_images.remove(&id);
                    }
                    // The open conversation may have gained images; the index sees new paths.
                    this.load_thread(cx);
                    this.rebuild_mail_index(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn selected_summary(&self) -> Option<&ConversationSummary> {
        let sel = self.selected.as_ref()?;
        self.conversations.iter().find(|c| self.row_ref(c) == *sel)
    }

    /// Summary of the open conversation, falling back to `self.thread` when the
    /// email has left the active list view (for example after archiving or moving
    /// it while keeping it open in the email modal).
    pub(super) fn active_summary(&self) -> Option<ConversationSummary> {
        if let Some(summary) = self.selected_summary() {
            return Some(summary.clone());
        }
        if self.thread.is_empty() {
            return None;
        }
        let pending = BTreeSet::new();
        let owner_email = self.account_email(&self.thread[0].account_id);
        let mut summary = ConversationSummary::from_messages(&self.thread, &owner_email, &pending)?;
        summary.snoozed_until = self
            .index_for(&summary.account_id)
            .and_then(|idx| idx.snoozed_until(&summary.id));
        Some(summary)
    }

    // ------------------------------------------------------------ navigation

    fn select_view(&mut self, view: MailboxView, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != view || self.all_inboxes || self.has_active_search() {
            self.unread_selection = None;
        }
        self.all_inboxes = false;
        if !self.search_query.is_empty() {
            self.search_query.clear();
            self.local_search_hits = None;
            self.local_search_coverage.clear();
            self.close_search_autocomplete(cx);
            let input = self.search_input.clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if self.composer.as_ref().is_some_and(|c| c.draft.kind != DraftKind::New) {
            self.close_composer(window, cx);
        }
        self.view = view;
        self.outbox_selected = None;
        self.outbox_preview = None;
        if self.mail_index_account.as_ref() != Some(&self.account.id) {
            self.reload_mail(cx);
        } else {
            if matches!(self.view, MailboxView::Kind(LabelKind::Drafts | LabelKind::Outbox)) {
                self.reload_drafts(cx);
            }
            self.refresh_mail();
        }
        if self.selected.is_none() || !self.conversations.iter().any(|c| Some(self.row_ref(c)) == self.selected) {
            self.set_selected(self.conversations.first().map(|c| self.row_ref(c)));
            self.marked.clear();
            self.expanded.clear();
            self.header_expanded.clear();
            self.load_thread(cx);
            self.fetch_conversation_extras(window, cx);
        }
        self.list_focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn has_active_search(&self) -> bool {
        !overlook_core::search::parse_query(&self.search_query).is_empty()
    }

    fn set_filter(&mut self, filter: ListFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.unread_selection = None;
        }
        self.filter = filter;
        self.refresh_mail();
        self.load_thread(cx);
        self.list_focus.focus(window, cx);
        cx.notify();
    }

    fn set_search(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_query.trim() != query.trim() {
            self.unread_selection = None;
        }
        self.search_query = query;
        self.search_generation += 1;
        self.online_search = OnlineSearch::Idle;
        if !self.has_active_search() {
            self.local_search_hits = None;
            self.local_search_coverage.clear();
            self.refresh_mail();
            self.load_thread(cx);
            cx.notify();
            return;
        }
        self.run_local_search(window, cx);
        self.start_online_search(window, cx);
        cx.notify();
    }

    /// Runs local FTS search and coverage lookup off the UI thread, discarding stale results
    /// via `search_generation`.
    fn run_local_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.search_generation;
        let query = self.search_query.clone();
        let all_inboxes = self.all_inboxes_active();
        let acct = self.account.id.clone();
        let target_accounts: Vec<AccountId> = if all_inboxes {
            self.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            vec![acct.clone()]
        };
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (hits, coverage) = cx
                .background_spawn({
                    let acct = acct.clone();
                    async move {
                        let mut by_account = HashMap::with_capacity(target_accounts.len());
                        for id in &target_accounts {
                            let found: BTreeSet<MessageId> = store.search(id, &query).unwrap_or_default().into_iter().collect();
                            by_account.insert(id.clone(), found);
                        }
                        let coverage = if all_inboxes {
                            format!("Searched cached mail across {} accounts on this device.", target_accounts.len())
                        } else {
                            store.search_coverage(&acct).map(|c| c.sentence()).unwrap_or_default()
                        };
                        (by_account, coverage)
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.search_generation != generation || this.all_inboxes_active() != all_inboxes || (!all_inboxes && this.account.id != acct) {
                    return;
                }
                this.local_search_hits = Some((generation, hits));
                this.local_search_coverage = coverage;
                this.refresh_mail();
                if this.has_active_search() && this.selected_summary().is_none() {
                    this.set_selected(this.conversations.first().map(|c| this.row_ref(c)));
                    this.marked.clear();
                    this.load_thread(cx);
                    this.fetch_conversation_extras(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// What the search covered, for the line above the results (from cached local coverage).
    fn search_coverage_line(&self, acct: &AccountId) -> String {
        let local = &self.local_search_coverage;
        let provider = self.provider_name(acct);
        let online = match &self.online_search {
            OnlineSearch::Idle => String::new(),
            OnlineSearch::Searching => format!(" · Searching {provider}…"),
            OnlineSearch::Done { added: 0 } => format!(" · {provider} has nothing more."),
            OnlineSearch::Done { added } => format!(" · {added} more from {provider}."),
            OnlineSearch::Offline => format!(" · Offline, so {provider} was not searched."),
            OnlineSearch::Failed(e) => format!(" · {provider} search failed: {e}"),
        };
        format!("{local}{online}")
    }

    /// Asks the provider for matches beyond what is on this device and downloads the ones
    /// that are missing, after a short pause so every keystroke does not become a request.
    fn start_online_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.all_inboxes_active() {
            return;
        }
        let query = self.search_query.trim().to_owned();
        if query.chars().count() < 2 || !self.has_active_search() {
            return;
        }
        let generation = self.search_generation;
        let acct = self.account.id.clone();
        if !self.connected(&acct) {
            self.online_search = OnlineSearch::Offline;
            self.search_coverage = self.search_coverage_line(&acct);
            return;
        }
        let Some(provider) = self.providers.get(&acct).map(|p| p.mail.clone()) else { return };
        let account = self.account.clone();
        let store = self.store.clone();
        let labels = self.labels.clone();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(450)).await;
            let still_current = this.update(cx, |this, cx| {
                if this.search_generation != generation || this.account.id != acct {
                    return false;
                }
                this.online_search = OnlineSearch::Searching;
                this.search_coverage = this.search_coverage_line(&this.account.id.clone());
                cx.notify();
                true
            });
            if !matches!(still_current, Ok(true)) {
                return;
            }
            let result = spawn_blocking_async(async move {
                const FETCH_LIMIT: usize = 25;
                let ids = provider.search(&account, &query, 60).await?;
                let missing: Vec<ProviderId> = ids
                    .into_iter()
                    .filter(|pid| store.message_id_for_provider_id(&account.id, pid).ok().flatten().is_none())
                    .take(FETCH_LIMIT)
                    .collect();
                if missing.is_empty() {
                    return Ok::<usize, overlook_provider::ProviderError>(0);
                }
                let mut messages = provider.fetch_messages(&account, &missing, &labels).await?;
                // IMAP rows arrive without a conversation; thread them like a sync would.
                crate::sync::reconcile_incoming(&store, &account.id, &mut messages, &mut Vec::new());
                let protected = store.pending_message_ids(&account.id).unwrap_or_default();
                store.merge_remote_messages(&messages, &protected).map_err(|e| overlook_provider::ProviderError::Temporary(e.to_string()))?;
                Ok(messages.len())
            })
            .await
            .unwrap_or_else(|| Err(overlook_provider::ProviderError::Temporary("search cancelled".into())));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.search_generation != generation || this.account.id != acct {
                    return;
                }
                let added = result.as_ref().copied().unwrap_or(0);
                this.online_search = match result {
                    Ok(added) => OnlineSearch::Done { added },
                    Err(overlook_provider::ProviderError::Offline) => OnlineSearch::Offline,
                    Err(e) => OnlineSearch::Failed(e.to_string()),
                };
                if added > 0 {
                    this.rebuild_mail_index(cx);
                    this.run_local_search(window, cx);
                } else {
                    this.search_coverage = this.search_coverage_line(&acct);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_selected(&mut self, id: Option<ConversationRef>) {
        if self.selected == id {
            return;
        }
        self.mark_read_generation += 1;
        if let Some(previous) = self.unread_selection.take() {
            if let Some(index) = self.position_of(&previous) {
                self.conversations.remove(index);
                self.marked.remove(&previous);
                self.rows_unread.set(self.conversations.iter().filter(|c| c.is_unread()).count());
                self.list_data_generation += 1;
            }
        }
        self.selected = id;
    }

    fn select_conversation(&mut self, id: Option<ConversationRef>, window: &mut Window, cx: &mut Context<Self>) {
        crate::watchdog::mark("open conversation");
        if self.composer.is_some() {
            self.close_composer(window, cx);
        }
        self.outbox_selected = None;
        self.expanded.clear();
        self.header_expanded.clear();
        self.reader_scroll.set_offset(point(px(0.), px(0.)));
        self.set_selected(id);
        self.marked.clear();
        self.load_thread(cx);
        self.fetch_conversation_extras(window, cx);
        // Reading marks the conversation read: a local change with its pending operation.
        let unread_acct = self.thread.first().map(|m| m.account_id.clone());
        let unread: Vec<MessageId> = self.thread.iter().filter(|m| !m.is_read).map(|m| m.id.clone()).collect();
        if let (Some(acct), false) = (unread_acct, unread.is_empty()) {
            match self.prefs.mark_as_read {
                MarkAsRead::WhenSelected => self.mark_open_conversation_read(&acct, unread, window, cx),
                MarkAsRead::AfterDelay => self.schedule_mark_open_read_after_delay(acct, unread, window, cx),
                MarkAsRead::Never => {}
            }
        }
        if self.is_message_window() {
            self.focus_handle.focus(window, cx);
        } else {
            self.list_focus.focus(window, cx);
            self.schedule_prerender(cx);
        }
        cx.notify();
    }

    fn schedule_mark_open_read_after_delay(
        &mut self,
        account: AccountId,
        unread: Vec<MessageId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mark_read_generation += 1;
        let generation = self.mark_read_generation;
        let selected = self.selected.clone();
        let delay = u64::from(self.prefs.mark_as_read_delay_secs.max(1));
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(delay)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.mark_read_generation == generation && this.selected == selected {
                    this.mark_open_conversation_read(&account, unread, window, cx);
                }
            });
        })
        .detach();
    }

    fn mark_open_conversation_read(&mut self, account: &AccountId, unread: Vec<MessageId>, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter == ListFilter::Unread && self.selected_summary().is_some_and(ConversationSummary::is_unread) {
            self.unread_selection = self.selected.clone();
        }
        self.set_read_for(account, unread, true, window, cx);
    }

    /// Renders the latest message of the conversations above and below the open one
    /// off-screen, so moving to them (j/k, or archive/delete landing on the next) shows
    /// them at once. Messages whose remote content would load are skipped: nothing is
    /// fetched for mail the user has not opened. HTML & inline-image preparation runs
    /// completely off the UI thread.
    fn schedule_prerender(&mut self, cx: &mut Context<Self>) {
        self.prerender = None;
        let Some(size) = crate::browser_body::reader_size() else { return };
        if self.prefs.remote_images == RemoteImages::Allow || self.reading_plain_text() {
            return;
        }
        let Some(i) = self.selected.as_ref().and_then(|sel| self.conversations.iter().position(|c| self.row_ref(c) == *sel)) else { return };
        let ids: Vec<MessageId> = [Some(i + 1), i.checked_sub(1)]
            .into_iter()
            .flatten()
            .filter_map(|j| self.conversations.get(j))
            .map(|c| c.latest_message_id.clone())
            .filter(|id| !self.remote_allowed.contains(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        let store = self.store.clone();
        let appearance = cx.palette().email_body_appearance(self.prefs.dark_message_body);
        let fonts = self.prefs.fonts.clone();
        self.prerender = Some(cx.spawn(async move |this, cx| {
            // Let the open message paint and quick j/k runs settle before starting.
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let pre_fonts = fonts.clone();
            let prepared: Vec<reader::PrerenderedDoc> = cx
                .background_spawn(async move {
                    let mut docs = Vec::new();
                    for id in ids {
                        let Some(m) = store.message(&id).ok().flatten() else { continue };
                        let Some(html_len) = m.body.html.as_ref().map(String::len) else {
                            continue; // Plain text is drawn natively.
                        };
                        let inline_count = m
                            .attachments
                            .iter()
                            .filter(|a| a.is_inline_image() && a.local_path.is_some())
                            .count();
                        let source = Self::message_source(&m);
                        let doc = appearance.prepare_document(&source, &pre_fonts);
                        let html = reader::resolve_inline_images_blocking(&m, doc.html);
                        let placeholder = m
                            .body
                            .text
                            .as_deref()
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .map(|t| SharedString::from(t.to_owned()));
                        docs.push(reader::PrerenderedDoc {
                            key: reader::PrerenderedDocKey {
                                message_id: m.id.clone(),
                                html_len,
                                inline_count,
                                appearance,
                                fonts: pre_fonts.clone(),
                            },
                            html,
                            remote_resources: doc.remote_resources,
                            placeholder,
                        });
                    }
                    docs
                })
                .await;
            for doc in prepared {
                let html = doc.html.clone();
                let job = this
                    .update(cx, |this, cx| {
                        // Cache prepared HTML so opening this message mounts BrowserBody on frame 0.
                        let mut cache = this.prerendered_docs.borrow_mut();
                        cache.retain(|d| d.key != doc.key);
                        cache.push_back(doc);
                        while cache.len() > 16 {
                            cache.pop_front();
                        }
                        drop(cache);
                        if this.reading_plain_text() || crate::browser_body::is_rendered(&html, false, appearance.dark_paper(), size) {
                            return None;
                        }
                        Some(crate::browser_body::prerender(html, false, appearance.dark_paper(), size, cx))
                    })
                    .ok()
                    .flatten();
                if let Some(job) = job {
                    job.await;
                }
            }
        }));
    }

    fn move_selection(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        if self.conversations.is_empty() {
            return;
        }
        let current = self.selected.as_ref().and_then(|sel| self.conversations.iter().position(|c| self.row_ref(c) == *sel));
        let next = match current {
            Some(i) => (i as i32 + delta).clamp(0, self.conversations.len() as i32 - 1) as usize,
            None => 0,
        };
        let target = self.row_ref(&self.conversations[next]);
        // Reveal the target before opening it, while the old row positions still apply.
        let ix = self.shown_rows.borrow().iter().position(|r| matches!(r, ListRow::Conversation(c) if self.row_ref(c) == target));
        if let Some(ix) = ix {
            self.list_state.scroll_to_reveal_item(ix);
        }
        if Some(&target) != self.selected.as_ref() {
            self.select_conversation(Some(target), window, cx);
        }
    }

    fn select_outbox_item(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        self.close_composer(window, cx);
        self.set_selected(None);
        self.marked.clear();
        self.thread.clear();
        self.outbox_selected = Some(id);
        self.prepare_outbox_preview(cx);
        cx.notify();
    }

    // --------------------------------------------------------- local changes

    fn queue_local_write(&self, account: AccountId, write: LocalWrite) {
        self.local_writes.lock().unwrap().push_back((account, write));
    }

    /// Applies a mailbox change: the list, counts and open conversation update at once in
    /// memory, then the store write (with its pending operation) and the sync to the
    /// provider run in the background, in the order the changes were made.
    fn apply_local(&mut self, change: LocalChange, window: &mut Window, cx: &mut Context<Self>) {
        let acct = self.account.id.clone();
        self.mail_index.apply(&change);
        self.mail_index_generation += 1;
        if self.thread.first().is_some_and(|m| m.account_id == acct) {
            self.apply_to_thread_for(&acct, std::slice::from_ref(&change));
        }
        self.refresh_mail();
        self.queue_local_write(acct, LocalWrite::Change(change));
        self.write_local_changes(window, cx);
        cx.notify();
    }

    /// Shows changes that are not in the store yet on the open conversation for `account`.
    pub(super) fn apply_to_thread_for(&mut self, account: &AccountId, changes: &[LocalChange]) {
        let labels = self.labels_for_account(account);
        let inbox = labels.iter().find(|l| l.kind == LabelKind::Inbox).map(|l| l.id.clone());
        let trash = labels.iter().find(|l| l.kind == LabelKind::Trash).map(|l| l.id.clone());
        for change in changes {
            let ids = change.message_ids();
            if matches!(change, LocalChange::DeleteForever { .. }) {
                self.thread.retain(|m| m.account_id != *account || !ids.contains(&m.id));
                continue;
            }
            for m in self.thread.iter_mut().filter(|m| m.account_id == *account && ids.contains(&m.id)) {
                overlook_store::apply_to_message(m, change, inbox.as_ref(), trash.as_ref());
            }
        }
    }

    /// Mailbox changes made in the window for `account` that the store does not have yet.
    fn unwritten_changes_for(&self, account: &AccountId) -> Vec<LocalChange> {
        let queued = self.local_writes.lock().unwrap();
        self.local_in_flight
            .iter()
            .chain(queued.iter())
            .filter_map(|(a, w)| match w {
                LocalWrite::Change(c) if a == account => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    /// Writes queued local changes on a background thread, then reads a fresh index and
    /// syncs. Only one write runs at a time, so changes reach the store in order.
    fn write_local_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.local_in_flight.is_empty() {
            return;
        }
        let batch: Vec<(AccountId, LocalWrite)> = self.local_writes.lock().unwrap().drain(..).collect();
        if batch.is_empty() {
            return;
        }
        self.local_in_flight = batch;
        let writes = self.local_in_flight.clone();
        let store = self.store.clone();
        let pending_writes = self.local_writes.clone();
        let mut accounts: BTreeSet<AccountId> = writes.iter().map(|(a, _)| a.clone()).collect();
        let mut sync_accounts: BTreeSet<AccountId> = writes
            .iter()
            .filter_map(|(a, w)| (!matches!(w, LocalWrite::Snooze { .. } | LocalWrite::CancelSnooze { .. })).then(|| a.clone()))
            .collect();
        let acct = self.account.id.clone();
        let other_accounts: Vec<AccountId> = accounts.iter().filter(|a| *a != &acct).cloned().collect();
        let window_handle = window.window_handle();
        let is_detached = self.is_detached();
        cx.spawn(async move |this, cx| {
            let (errors, index, count, other_indexes) = cx
                .background_spawn({
                    let store = store.clone();
                    let acct = acct.clone();
                    async move {
                        let errors = apply_local_writes(&store, writes);
                        let refreshed_others: Vec<(AccountId, MailIndex)> = other_accounts
                            .into_iter()
                            .filter_map(|id| store.mail_index(&id).ok().map(|idx| (id, idx)))
                            .collect();
                        (errors, store.mail_index(&acct), store.message_count(&acct).unwrap_or(0), refreshed_others)
                    }
                })
                .await;
            let updated = window_handle
                .update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.local_in_flight.clear();
                        for e in &errors {
                            crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save that change: {e}"));
                        }
                        if !this.local_writes.lock().unwrap().is_empty() {
                            // More changes arrived while writing; this index is already behind them.
                            this.write_local_changes(window, cx);
                            return;
                        }
                        let mut needs_refresh = false;
                        if this.account.id == acct {
                            if let Ok(index) = index {
                                this.account_message_count = count;
                                this.replace_mail_index(index);
                                this.mail_index_generation += 1;
                                needs_refresh = true;
                            }
                        }
                        for (other_id, other_index) in other_indexes {
                            if other_id != this.account.id && (this.all_inboxes_active() || this.other_indexes.contains_key(&other_id)) {
                                this.cache_other_index(other_id.clone(), other_index);
                                if this.all_inboxes_active() {
                                    needs_refresh = true;
                                }
                            }
                        }
                        if needs_refresh {
                            this.refresh_mail();
                        }
                        this.mark_counts_stale(accounts.iter().cloned());
                        this.refresh_account_counts(cx);
                        if accounts.contains(&this.offline.id) {
                            // Offline files follow: moved, deleted, and their state saved beside them.
                            this.sync_offline_files(cx);
                        }
                        for acct in sync_accounts.iter().cloned() {
                            this.next_retry.remove(&acct);
                            if this.connected(&acct) {
                                this.sync_account(acct, window, cx);
                            }
                        }
                        // Show the change in the other windows now rather than after the sync.
                        if this.is_detached() {
                            this.notify_owner(cx);
                        } else {
                            this.reload_folder_windows(accounts.clone(), cx);
                        }
                        cx.notify();
                    })
                    .is_ok()
                })
                .unwrap_or(false);
            if !updated {
                // The window closed while a write was in flight: drain any follow-up changes
                // that queued behind it in strict order, then reload and sync via the main window.
                loop {
                    let remaining: Vec<(AccountId, LocalWrite)> = pending_writes.lock().unwrap().drain(..).collect();
                    if remaining.is_empty() {
                        break;
                    }
                    accounts.extend(remaining.iter().map(|(a, _)| a.clone()));
                    sync_accounts.extend(remaining.iter().filter_map(|(a, w)| {
                        (!matches!(w, LocalWrite::Snooze { .. } | LocalWrite::CancelSnooze { .. })).then(|| a.clone())
                    }));
                    let store = store.clone();
                    let more_errors = cx
                        .background_spawn(async move { apply_local_writes(&store, remaining) })
                        .await;
                    for e in more_errors {
                        tracing::warn!("could not save queued change after window close: {e}");
                    }
                }
                if is_detached {
                    let _ = cx.update(|cx| {
                        if let Some((parent, window)) = crate::lifecycle::live_main(cx) {
                            parent.update(cx, |main, cx| {
                                main.mark_counts_stale(accounts.iter().cloned());
                                main.reload(cx);
                                main.reload_folder_windows(accounts.iter().cloned(), cx);
                            });
                            let _ = window.update(cx, |_, window, cx| {
                                parent.update(cx, |main, cx| {
                                    for acct in sync_accounts.iter().cloned() {
                                        main.next_retry.remove(&acct);
                                        if main.connected(&acct) {
                                            main.sync_account(acct, window, cx);
                                        }
                                    }
                                });
                            });
                        } else {
                            crate::lifecycle::with_sync_owner(cx, |main, window, cx| {
                                for acct in sync_accounts.iter().cloned() {
                                    main.next_retry.remove(&acct);
                                    if main.connected(&acct) {
                                        main.sync_account(acct, window, cx);
                                    }
                                }
                            });
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn selected_message_ids(&self) -> Vec<MessageId> {
        self.thread.iter().map(|m| m.id.clone()).collect()
    }

    // ------------------------------------------------------------ multi-select
    //
    // Every list row is a conversation, and an action on a row takes all of the
    // conversation's messages (`message_ids_in`), wherever they are filed: the same as the
    // single-selection actions always did through `thread`. Permanent deletion is the one
    // exception (see `on_delete_forever`). A per-message list mode would change only
    // `target_message_ids`.

    /// The rows an action applies to, newest first: the marked set, else the open one.
    pub(crate) fn target_conversations(&self) -> Vec<ConversationRef> {
        if self.marked.is_empty() {
            return self.selected.iter().cloned().collect();
        }
        self.target_rows().map(|c| self.row_ref(c)).collect()
    }

    /// The summaries of the target rows, in list order. Membership is a set lookup, so a
    /// Select All over a long list stays linear (the toolbar asks several times a frame).
    fn target_rows(&self) -> impl Iterator<Item = &ConversationSummary> + '_ {
        self.conversations.iter().filter(move |c| {
            let key = self.row_ref(c);
            if self.marked.is_empty() {
                self.selected.as_ref() == Some(&key)
            } else {
                self.marked.contains(&key)
            }
        })
    }

    /// More than one row is selected: the reader shows a count and reply is off.
    pub(crate) fn multi_selected(&self) -> bool {
        self.marked.len() > 1
    }

    /// The messages an action applies to: every message of each marked conversation, or
    /// the open thread.
    pub(crate) fn target_message_ids(&self) -> Vec<MessageId> {
        if self.marked.is_empty() {
            return self.selected_message_ids();
        }
        self.target_conversations().iter().flat_map(|c| self.message_ids_in(c)).collect()
    }

    /// The target messages grouped by their owning account, preserving per-account action ownership.
    pub(crate) fn target_message_ids_by_account(&self) -> std::collections::BTreeMap<AccountId, Vec<MessageId>> {
        let mut by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>> = std::collections::BTreeMap::new();
        if self.marked.is_empty() {
            for m in &self.thread {
                by_account.entry(m.account_id.clone()).or_default().push(m.id.clone());
            }
            return by_account;
        }
        for c in self.target_conversations() {
            let ids = self.message_ids_in(&c);
            if !ids.is_empty() {
                by_account.entry(c.account_id).or_default().extend(ids);
            }
        }
        by_account
    }

    /// What the target rows have in common, for menu and toolbar wording.
    pub(super) fn selection_state(&self) -> list_menu::SelectionState {
        if self.all_inboxes_active() {
            list_menu::selection_state_for(self.target_rows(), |acct| self.labels_for_account(acct))
        } else {
            list_menu::selection_state(self.target_rows(), &self.labels)
        }
    }

    /// `(all in Trash, any in Inbox)` for the target rows: the open thread's own labels for
    /// a single selection, the summaries' for a set.
    pub(crate) fn removal_state(&self) -> (bool, bool) {
        if self.marked.is_empty() {
            return self.thread_state();
        }
        let state = self.selection_state();
        (state.all_in_trash, state.any_in_inbox)
    }

    pub(crate) fn clear_marked(&mut self) {
        self.marked.clear();
    }

    /// Moves the anchor without the side effects of opening a conversation: nothing is
    /// marked read and focus stays put. With `keep_marked` the set survives, as it must
    /// when the anchor moves inside it.
    fn select_quietly(&mut self, id: Option<ConversationRef>, keep_marked: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() {
            self.close_composer(window, cx);
        }
        self.outbox_selected = None;
        self.expanded.clear();
        self.header_expanded.clear();
        self.reader_scroll.set_offset(point(px(0.), px(0.)));
        self.set_selected(id);
        if !keep_marked {
            self.marked.clear();
        }
        self.load_thread(cx);
        self.fetch_conversation_extras(window, cx);
        self.schedule_prerender(cx);
        cx.notify();
    }

    /// Right-click targets the row under the pointer: a row outside the selection becomes
    /// the selection (shown in the reader, not marked read); a marked row keeps the set.
    /// While a reply is being written the open thread stays put, so the row is marked as
    /// the menu's target instead of opened: closing the composer over a right-click would
    /// discard or file the draft unasked.
    pub(crate) fn mark_for_menu(&mut self, id: &ConversationRef, window: &mut Window, cx: &mut Context<Self>) {
        let in_selection = if self.marked.is_empty() { self.selected.as_ref() == Some(id) } else { self.marked.contains(id) };
        if in_selection {
            return;
        }
        if self.composer.is_some() {
            self.marked.clear();
            self.marked.insert(id.clone());
            cx.notify();
        } else {
            self.select_quietly(Some(id.clone()), false, window, cx);
        }
    }

    fn position_of(&self, id: &ConversationRef) -> Option<usize> {
        self.conversations.iter().position(|c| self.row_ref(c) == *id)
    }

    /// Ctrl-click: adds or removes a row. The anchor follows if it was removed, and a set
    /// of one collapses back to a plain selection.
    pub(crate) fn toggle_marked(&mut self, id: ConversationRef, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_empty() {
            if let Some(sel) = self.selected.clone() {
                self.marked.insert(sel);
            }
        }
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        let anchor_marked = self.selected.as_ref().is_some_and(|s| self.marked.contains(s));
        if !anchor_marked {
            let newest = self.conversations.iter().map(|c| self.row_ref(c)).find(|c| self.marked.contains(c));
            self.select_quietly(newest, true, window, cx);
        }
        if self.marked.len() == 1 {
            self.marked.clear();
        }
        cx.notify();
    }

    /// Shift-click: marks every row between the anchor and `id`.
    pub(crate) fn extend_marked_to(&mut self, id: ConversationRef, window: &mut Window, cx: &mut Context<Self>) {
        let Some(anchor) = self.selected.as_ref().and_then(|s| self.position_of(s)) else {
            return self.select_conversation(Some(id), window, cx);
        };
        let Some(end) = self.position_of(&id) else { return };
        self.mark_range(anchor, end);
        cx.notify();
    }

    fn mark_range(&mut self, anchor: usize, end: usize) {
        let (lo, hi) = (anchor.min(end), anchor.max(end));
        self.marked = self.conversations[lo..=hi].iter().map(|c| self.row_ref(c)).collect();
        if self.marked.len() == 1 {
            self.marked.clear();
        }
    }

    /// Shift-arrows: grows or shrinks the range from the anchor one row at a time.
    fn extend_selection(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        if self.conversations.is_empty() {
            return;
        }
        let Some(anchor) = self.selected.as_ref().and_then(|s| self.position_of(s)) else {
            return self.move_selection(delta, window, cx);
        };
        // The moving end is whichever edge of the range the anchor is not on.
        let positions: Vec<usize> = self.marked.iter().filter_map(|id| self.position_of(id)).collect();
        let (lo, hi) = (positions.iter().copied().min().unwrap_or(anchor), positions.iter().copied().max().unwrap_or(anchor));
        let end = if hi > anchor { hi } else { lo };
        let next = (end as i32 + delta).clamp(0, self.conversations.len() as i32 - 1) as usize;
        self.mark_range(anchor, next);
        let target = self.row_ref(&self.conversations[next]);
        let ix = self.shown_rows.borrow().iter().position(|r| matches!(r, ListRow::Conversation(c) if self.row_ref(c) == target));
        if let Some(ix) = ix {
            self.list_state.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    fn select_all_conversations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conversations.len() < 2 {
            return;
        }
        if self.selected.as_ref().and_then(|s| self.position_of(s)).is_none() {
            self.select_quietly(self.conversations.first().map(|c| self.row_ref(c)), true, window, cx);
        }
        self.marked = self.conversations.iter().map(|c| self.row_ref(c)).collect();
        cx.notify();
    }

    /// The row to open once `removed` have left the list: the one after the last of them,
    /// else the one before the first.
    fn neighbour_after_removal_of(&self, removed: &[ConversationRef]) -> Option<ConversationRef> {
        let positions: Vec<usize> = removed.iter().filter_map(|id| self.position_of(id)).collect();
        let (lo, hi) = (*positions.iter().min()?, *positions.iter().max()?);
        self.conversations
            .get(hi + 1)
            .or_else(|| if lo > 0 { self.conversations.get(lo - 1) } else { None })
            .map(|c| self.row_ref(c))
    }

    /// The row to land on once the target rows are gone.
    fn removal_neighbour(&self) -> Option<ConversationRef> {
        self.neighbour_after_removal_of(&self.target_conversations())
    }

    /// Whether `account`'s server deletes single messages for good (IMAP).
    pub(crate) fn can_delete_forever_for(&self, account: &AccountId) -> bool {
        self.providers.get(account).is_some_and(|p| p.mail.supports_delete_forever())
    }

    /// Whether the active account's server deletes single messages for good (IMAP).
    pub(crate) fn can_delete_forever(&self) -> bool {
        self.can_delete_forever_for(&self.account.id)
    }

    /// Whether every targeted account supports permanent single-message deletion.
    pub(crate) fn can_delete_forever_selected(&self) -> bool {
        let targets = self.target_conversations();
        if targets.is_empty() {
            return self.can_delete_forever();
        }
        targets.iter().all(|c| self.can_delete_forever_for(&c.account_id))
    }

    /// Whether every message is in Trash / has the Inbox label, for toolbar wording.
    pub(crate) fn thread_state(&self) -> (bool, bool) {
        let labels = self
            .thread
            .first()
            .map(|m| self.labels_for_account(&m.account_id))
            .unwrap_or(&self.labels);
        let trash = labels.iter().find(|l| l.kind == LabelKind::Trash).map(|l| l.id.clone());
        let inbox = labels.iter().find(|l| l.kind == LabelKind::Inbox).map(|l| l.id.clone());
        let in_trash = !self.thread.is_empty() && trash.as_ref().is_some_and(|t| self.thread.iter().all(|m| m.has_label(t)));
        let in_inbox = inbox.as_ref().is_some_and(|i| self.thread.iter().any(|m| m.has_label(i)));
        (in_trash, in_inbox)
    }

    pub(crate) fn archive_by_account(&mut self, by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>>, window: &mut Window, cx: &mut Context<Self>) {
        if by_account.is_empty() {
            return;
        }
        let next = self.removal_neighbour();
        let multi_account = by_account.len() > 1;
        for (i, (acct, ids)) in by_account.into_iter().enumerate() {
            let toast = !multi_account || i == 0;
            self.perform_for(acct, "Archived", vec![LocalChange::Archive { message_ids: ids }], toast, window, cx);
        }
        self.select_after_removal(next, window, cx);
    }

    pub(crate) fn trash_by_account(&mut self, by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>>, window: &mut Window, cx: &mut Context<Self>) {
        if by_account.is_empty() {
            return;
        }
        let next = self.removal_neighbour();
        let multi_account = by_account.len() > 1;
        for (i, (acct, ids)) in by_account.into_iter().enumerate() {
            let toast = !multi_account || i == 0;
            self.perform_for(acct, "Moved to Trash", vec![LocalChange::Trash { message_ids: ids }], toast, window, cx);
        }
        self.select_after_removal(next, window, cx);
    }

    pub(crate) fn move_target_to_inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let by_account = self.target_message_ids_by_account();
        self.move_to_inbox_by_account(by_account, window, cx);
    }

    pub(crate) fn move_to_inbox_by_account(&mut self, by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>>, window: &mut Window, cx: &mut Context<Self>) {
        if by_account.is_empty() {
            return;
        }
        let next = self.removal_neighbour();
        let multi_account = by_account.len() > 1;
        for (i, (acct, ids)) in by_account.into_iter().enumerate() {
            let changes = self.changes_to_inbox_for(&acct, &ids);
            let toast = !multi_account || i == 0;
            self.perform_for(acct, "Moved to Inbox", changes, toast, window, cx);
        }
        self.select_after_removal(next, window, cx);
    }

    /// What putting `ids` of `account` back in its Inbox changes.
    pub(crate) fn changes_to_inbox_for(&self, account: &AccountId, ids: &[MessageId]) -> Vec<LocalChange> {
        let labels = self.labels_for_account(account);
        let of_kind = |kind: LabelKind| labels.iter().find(|l| l.kind == kind).map(|l| l.id.clone());
        let (trash, spam) = (of_kind(LabelKind::Trash), of_kind(LabelKind::Spam));
        let index = self.index_for(account);
        let with_label = |label: &Option<LabelId>| -> Vec<MessageId> {
            ids.iter()
                .filter(|id| index.and_then(|idx| idx.message(id)).is_some_and(|m| label.as_ref().is_some_and(|l| m.has_label(l))))
                .cloned()
                .collect()
        };
        let trashed = with_label(&trash);
        let junk = with_label(&spam);
        let others: Vec<MessageId> = ids.iter().filter(|id| !trashed.contains(id)).cloned().collect();
        let mut changes = vec![LocalChange::Untrash { message_ids: trashed }];
        if let (Some(spam), false) = (spam, junk.is_empty()) {
            changes.push(LocalChange::RemoveLabel { message_ids: junk, label_id: spam });
        }
        if let Some(inbox) = of_kind(LabelKind::Inbox) {
            changes.push(LocalChange::AddLabel { message_ids: others, label_id: inbox });
        }
        changes
    }

    /// Applies a user label in `account` and, like moving to a folder, takes the messages out of the Inbox.
    pub(crate) fn move_to_label_for(&mut self, account: AccountId, ids: Vec<MessageId>, label_id: LabelId, window: &mut Window, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        if self.is_offline(&account) {
            return self.move_offline(ids, label_id, window, cx);
        }
        let labels = self.labels_for_account(&account);
        // Another account's label would fail while the Archive below went through.
        let Some(name) = labels.iter().find(|l| l.id == label_id).map(|l| l.name.clone()) else { return };
        let inbox = labels.iter().find(|l| l.kind == LabelKind::Inbox).map(|l| l.id.clone());
        let index = self.index_for(&account);
        let was_in_inbox: Vec<MessageId> = ids
            .iter()
            .filter(|id| index.and_then(|idx| idx.message(id)).is_some_and(|m| inbox.as_ref().is_some_and(|i| m.has_label(i))))
            .cloned()
            .collect();
        let next = self.removal_neighbour();
        let changes = vec![LocalChange::AddLabel { message_ids: ids, label_id }, LocalChange::Archive { message_ids: was_in_inbox }];
        self.perform_for(account, format!("Moved to {name}"), changes, true, window, cx);
        self.select_after_removal(next, window, cx);
    }

    /// Handles a conversation dropped onto a Move destination (from the palette or active account's sidebar).
    pub(crate) fn drop_on_view(&mut self, drag: ConversationDrag, view: MailboxView, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_on_account_view(drag, None, view, window, cx);
    }

    /// Handles a conversation dropped onto a sidebar destination (optionally scoped to `target_account`).
    pub(crate) fn drop_on_account_view(&mut self, drag: ConversationDrag, target_account: Option<AccountId>, view: MailboxView, window: &mut Window, cx: &mut Context<Self>) {
        let conversations: Vec<ConversationRef> = match &drag.mail {
            DraggedMail::Conversation(c) => vec![c.clone()],
            DraggedMail::Selection => self.target_conversations(),
        };
        let mut by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>> = std::collections::BTreeMap::new();
        let mut latest_by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>> = std::collections::BTreeMap::new();
        for c in &conversations {
            let ids = self.message_ids_in(c);
            if !ids.is_empty() {
                by_account.entry(c.account_id.clone()).or_default().extend(ids);
            }
            if let Some(row) = self.conversations.iter().find(|row| self.row_ref(row) == *c) {
                latest_by_account.entry(c.account_id.clone()).or_default().push(row.latest_message_id.clone());
            }
        }
        if by_account.is_empty() {
            return;
        }
        if self.offline_active() {
            if let MailboxView::Label(label_id) = view {
                let ids: Vec<MessageId> = by_account.into_values().flatten().collect();
                self.move_offline(ids, label_id, window, cx);
            }
            return;
        }
        // Moving into a specific user label requires the target account to match the messages' account.
        if let MailboxView::Label(label_id) = &view {
            let owner = target_account.or_else(|| (by_account.len() == 1).then(|| by_account.keys().next().cloned()).flatten());
            let Some(owner) = owner else {
                return crate::ui::toast(window, cx, crate::notify::Level::Info, "Select conversations from one account to move to a folder.");
            };
            // The folder must be that account's too: the Move picker can offer the active
            // account's folders for another account's mail in All Inboxes. Nothing is changed.
            let foreign_folder = !self.labels_for_account(&owner).iter().any(|l| &l.id == label_id);
            if foreign_folder || by_account.keys().any(|a| a != &owner) {
                return crate::ui::toast(window, cx, crate::notify::Level::Info, "Conversations can only be moved to folders in their own account.");
            }
            let ids = by_account.remove(&owner).unwrap_or_default();
            self.move_to_label_for(owner, ids, label_id.clone(), window, cx);
            self.note_recent_move(view);
            return;
        }
        match view.clone() {
            MailboxView::Kind(LabelKind::Inbox) => self.move_to_inbox_by_account(by_account, window, cx),
            MailboxView::Kind(LabelKind::Archive) => self.archive_by_account(by_account, window, cx),
            MailboxView::Kind(LabelKind::Trash) => self.trash_by_account(by_account, window, cx),
            MailboxView::Kind(LabelKind::Starred) => {
                for (acct, ids) in latest_by_account {
                    self.set_starred_for(acct, ids, true, window, cx);
                }
                return;
            }
            MailboxView::Kind(LabelKind::Spam) => {
                let next = self.removal_neighbour();
                let mut moved = false;
                for (acct, ids) in by_account {
                    let spam = self.labels_for_account(&acct).iter().find(|l| l.kind == LabelKind::Spam).map(|l| l.id.clone());
                    if let Some(spam_id) = spam {
                        let inbox = self.labels_for_account(&acct).iter().find(|l| l.kind == LabelKind::Inbox).map(|l| l.id.clone());
                        let index = self.index_for(&acct);
                        let was_in_inbox: Vec<MessageId> = ids
                            .iter()
                            .filter(|id| index.and_then(|idx| idx.message(id)).is_some_and(|m| inbox.as_ref().is_some_and(|i| m.has_label(i))))
                            .cloned()
                            .collect();
                        let changes = vec![LocalChange::AddLabel { message_ids: ids, label_id: spam_id }, LocalChange::Archive { message_ids: was_in_inbox }];
                        self.perform_for(acct, "Moved to Junk", changes, !moved, window, cx);
                        moved = true;
                    }
                }
                if moved {
                    self.select_after_removal(next, window, cx);
                }
            }
            _ => return crate::ui::toast(window, cx, crate::notify::Level::Info, "Messages can be dropped on Inbox, Archive, Trash, Junk, Starred, or a label."),
        }
        if !self.all_inboxes_active() {
            self.note_recent_move(view);
        }
    }

    /// The destinations the Move picker can offer: Inbox, Archive, Junk (when the account
    /// has one), Trash and the user labels, without the mailbox being shown.
    pub(crate) fn move_destinations(&self) -> Vec<(MailboxView, String)> {
        if self.offline_active() {
            // Offline mail moves between offline folders only.
            let mut out: Vec<(MailboxView, String)> = self.labels.iter().filter(|l| l.kind == LabelKind::User).map(|l| (MailboxView::Label(l.id.clone()), Self::offline_folder_name(&l.name))).collect();
            out.sort_by_cached_key(|(_, name)| name.to_lowercase());
            out.retain(|(v, _)| v != &self.view);
            return out;
        }
        let target_accounts: BTreeSet<AccountId> = self.target_conversations().into_iter().map(|c| c.account_id).collect();
        let single_account = if target_accounts.len() == 1 {
            target_accounts.into_iter().next()
        } else if target_accounts.is_empty() {
            Some(self.account.id.clone())
        } else {
            None
        };
        let mut out = vec![
            (MailboxView::Kind(LabelKind::Inbox), "Inbox".to_owned()),
            (MailboxView::Kind(LabelKind::Archive), "Archive".to_owned()),
        ];
        let has_spam = match &single_account {
            Some(acct) => self.labels_for_account(acct).iter().any(|l| l.kind == LabelKind::Spam),
            None => self.accounts.iter().any(|a| self.labels_for_account(&a.id).iter().any(|l| l.kind == LabelKind::Spam)),
        };
        if has_spam {
            out.push((MailboxView::Kind(LabelKind::Spam), "Junk".to_owned()));
        }
        out.push((MailboxView::Kind(LabelKind::Trash), "Trash".to_owned()));
        if let Some(acct) = single_account {
            let mut user: Vec<&Label> = self.labels_for_account(&acct).iter().filter(|l| l.kind == LabelKind::User).collect();
            user.sort_by_cached_key(|l| overlook_core::sidebar::folder_title(&l.name).to_lowercase());
            out.extend(user.into_iter().map(|l| (MailboxView::Label(l.id.clone()), overlook_core::sidebar::folder_title(&l.name).to_owned())));
        }
        let current_view = if self.all_inboxes_active() { MailboxView::Kind(LabelKind::Inbox) } else { self.view.clone() };
        out.retain(|(v, _)| v != &current_view);
        out
    }

    fn recent_moves_key(&self) -> String {
        format!("recent_moves:{}", self.account.id.0)
    }

    fn load_recent_moves(&mut self) {
        self.recent_moves = self.store.setting::<Vec<MailboxView>>(&self.recent_moves_key()).ok().flatten().unwrap_or_default();
    }

    /// Remembers a move destination for the picker's Recent group (the last few, newest first).
    fn note_recent_move(&mut self, view: MailboxView) {
        self.recent_moves.retain(|v| v != &view);
        self.recent_moves.insert(0, view);
        self.recent_moves.truncate(RECENT_MOVES);
        self.save_setting(&self.recent_moves_key(), &self.recent_moves);
    }

    fn select_after_removal(&mut self, next: Option<ConversationRef>, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_message_window() {
            // Stay in the message window with this email until closed or sent,
            // unless it was permanently deleted.
            if self.thread.is_empty() {
                window.remove_window();
            }
            return;
        }
        if self.marked.len() > 1 {
            // A bulk action is over: whatever is left is a plain selection again.
            self.marked.clear();
        }
        if self.selected.is_none() || !self.conversations.iter().any(|c| Some(self.row_ref(c)) == self.selected) {
            let next = next.filter(|target| self.conversations.iter().any(|c| self.row_ref(c) == *target));
            self.select_conversation(next, window, cx);
        }
    }

    pub(crate) fn set_read_for(&mut self, account: &AccountId, ids: Vec<MessageId>, read: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !ids.is_empty() {
            self.apply_local_for(account, overlook_store::LocalChange::SetRead { message_ids: ids, read }, window, cx);
        }
    }

    /// The view whose shown messages starring picks from. Search results show whole
    /// conversations whatever folder the search began in, so there the newest message
    /// outside Trash is starred, which keeps the conversation in Starred.
    fn star_view(&self) -> MailboxView {
        if self.all_inboxes_active() || self.has_active_search() {
            MailboxView::Kind(LabelKind::Inbox)
        } else {
            self.view.clone()
        }
    }

    /// Stars or unstars conversations or individual messages (when conversation grouping is off).
    /// Starring a whole conversation marks its newest message; unstarring clears every starred
    /// message in it, so none stays in Starred (#39).
    pub(crate) fn star_conversations(&mut self, conversations: Vec<ConversationRef>, starred: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut convs_by_account: std::collections::BTreeMap<AccountId, Vec<ConversationId>> = std::collections::BTreeMap::new();
        let mut msgs_by_account: std::collections::BTreeMap<AccountId, BTreeSet<MessageId>> = std::collections::BTreeMap::new();
        let mut accounts: BTreeSet<AccountId> = BTreeSet::new();
        for c in conversations {
            accounts.insert(c.account_id.clone());
            if let Some(mid) = c.message_id {
                msgs_by_account.entry(c.account_id).or_default().insert(mid);
            } else {
                convs_by_account.entry(c.account_id).or_default().push(c.id);
            }
        }
        let view = self.star_view();
        for acct in accounts {
            let mut ids = msgs_by_account.remove(&acct).unwrap_or_default();
            if let Some(convs) = convs_by_account.remove(&acct) {
                if let Some(idx) = self.index_for(&acct) {
                    ids.extend(idx.star_targets(&convs, &view, starred));
                }
            }
            if !ids.is_empty() {
                self.set_starred_for(acct, ids.into_iter().collect(), starred, window, cx);
            }
        }
    }

    pub(crate) fn set_starred_for(&mut self, account: AccountId, ids: Vec<MessageId>, starred: bool, window: &mut Window, cx: &mut Context<Self>) {
        let title = if starred { "Starred" } else { "Unstarred" };
        self.perform_for(account, title, vec![LocalChange::SetStarred { message_ids: ids, starred }], false, window, cx);
    }

    // --------------------------------------------------------------- compose

    /// Opens the composer from a `mailto:` link.
    pub(crate) fn compose_mailto(&mut self, m: overlook_core::mailto::Mailto, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_account() {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "Add an account to send mail.");
            return;
        }
        let mut draft = Draft::new(self.writing_account().id, DraftKind::New, now());
        draft.to = m.to;
        draft.cc = m.cc;
        draft.bcc = m.bcc;
        draft.subject = m.subject;
        draft.body_text = m.body;
        self.apply_signature(&mut draft, self.default_signature_id(false).as_deref());
        self.set_module(Module::Mail, window, cx);
        self.outbox_selected = None;
        self.open_composer(draft, window, cx);
    }

    pub(crate) fn compose_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_message_window() && self.in_main_window(cx, |this, window, cx| this.compose_new(window, cx)) {
            return;
        }
        let mut draft = Draft::new(self.writing_account().id, DraftKind::New, now());
        self.apply_signature(&mut draft, self.default_signature_id(false).as_deref());
        self.outbox_selected = None;
        self.open_composer(draft, window, cx);
    }

    /// Reply or reply-all according to the "default reply" preference.
    pub(crate) fn reply_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = if self.prefs.reply_all_by_default { DraftKind::ReplyAll } else { DraftKind::Reply };
        self.reply(kind, window, cx);
    }

    pub(crate) fn reply(&mut self, kind: DraftKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.thread.iter().max_by_key(|m| m.date).cloned() else { return };
        self.reply_to(kind, source, window, cx);
    }

    /// Replies to or forwards one particular message of the conversation.
    pub(crate) fn reply_to(&mut self, kind: DraftKind, source: Message, window: &mut Window, cx: &mut Context<Self>) {
        if self.reuse_reply(kind, &source, window, cx) { return; }
        // Use the thread's owning mail account; offline copies fall back to the writing account.
        let reply_acct = self.reply_account_for(&source);
        let reply_owner = Address::named(&reply_acct.display_name, &reply_acct.email);
        let mut draft = Draft::in_response_to_with(reply_acct.id.clone(), kind, &source, &reply_owner, now(), self.prefs.quote_on_reply);
        // The quoted original is appended at send time and shown collapsed under the editor, and
        // the signature goes between what is written and the quote.
        self.apply_signature(&mut draft, self.default_signature_id_for(&reply_acct.id, true).as_deref());
        // Open at once; the new draft is written in the background.
        let to_save = draft.clone();
        self.open_composer(draft, window, cx);
        if kind == DraftKind::Forward {
            // A forward carries the original's attachments along with its text.
            self.attach_forwarded(to_save.id.clone(), source, window, cx);
        }
        self.save_new_draft_in_background(to_save, window, cx);
    }

    /// Sends a message from the Sent folder again: a new message with the same recipients,
    /// subject, body and attachments, open in the composer for any changes first.
    pub(crate) fn resend_message(&mut self, source: Message, window: &mut Window, cx: &mut Context<Self>) {
        if !source.body.is_cached() {
            crate::ui::toast(window, cx, crate::notify::Level::Warning, "This message hasn’t been downloaded yet.");
            return;
        }
        let reply_acct = self.reply_account_for(&source);
        let draft = Draft::resend_of(reply_acct.id, &source, now());
        let to_save = draft.clone();
        self.open_composer(draft, window, cx);
        self.attach_forwarded(to_save.id.clone(), source, window, cx);
        self.save_new_draft_in_background(to_save, window, cx);
    }

    pub(super) fn mark_draft_unwanted(&self, id: DraftId) {
        self.unwanted_drafts.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
    }

    pub(super) fn is_draft_unwanted(&self, id: &DraftId) -> bool {
        self.unwanted_drafts.lock().unwrap_or_else(|e| e.into_inner()).contains(id)
    }

    /// Writes a draft that was just opened in the composer. Until it commits, the composer is
    /// not marked saved (nothing has been typed yet, so nothing can be lost).
    fn save_new_draft_in_background(&mut self, to_save: Draft, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = &mut self.composer { c.pending_saves += 1; }
        let store = self.store.clone();
        let draft_id = to_save.id.clone();
        let draft_account = to_save.account_id.clone();
        let outgoing_dir = self.outgoing_dir.clone();
        let unwanted = self.unwanted_drafts.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    composer::save_editing_draft_or_cleanup(&store, &outgoing_dir, &unwanted, &to_save)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id) { c.pending_saves = c.pending_saves.saturating_sub(1); }
                match result {
                    Ok(false) => {
                        this.reload_drafts(cx);
                    }
                    Ok(true) if this.is_draft_unwanted(&draft_id) => {
                        let _ = this.store.delete_draft(&draft_account, &draft_id);
                        this.forget_staged_files(&draft_id);
                        this.reload_drafts(cx);
                    }
                    Ok(true) => {
                        if let Some(c) = this.composer.as_mut().filter(|c| c.draft.id == draft_id && c.last_saved.is_none()) {
                            c.last_saved = Some(now());
                        }
                        this.reload_drafts(cx);
                    }
                    Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t start the draft: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_draft(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        if self.activate_detached_draft(&id, cx) { return; }
        // Protect the stored row before reading it, through the handoff to the
        // permanent composer guard. Otherwise a concurrent discard can reopen it.
        let _opening = self.store.edit_draft(&id);
        if let Ok(Some(draft)) = self.store.draft(&id) {
            if draft.state != DraftState::Editing { return; }
            if let Some(conv) = draft.conversation_id.clone() {
                let target = if self.prefs.group_by_conversation {
                    Some(ConversationRef {
                        account_id: draft.account_id.clone(),
                        id: conv,
                        message_id: None,
                    })
                    .filter(|t| self.conversations.iter().any(|c| self.row_ref(c) == *t))
                } else {
                    draft
                        .in_reply_to
                        .as_ref()
                        .map(|mid| ConversationRef {
                            account_id: draft.account_id.clone(),
                            id: conv.clone(),
                            message_id: Some(mid.clone()),
                        })
                        .filter(|t| self.conversations.iter().any(|c| self.row_ref(c) == *t))
                        .or_else(|| {
                            self.conversations
                                .iter()
                                .find(|c| c.account_id == draft.account_id && c.id == conv)
                                .map(|c| self.row_ref(c))
                        })
                };
                // Show the conversation or message being replied to, if it is in this view.
                if let Some(target) = target {
                    self.set_selected(Some(target));
                    self.marked.clear();
                    self.load_thread(cx);
                }
            }
            self.open_composer(draft, window, cx);
            if let Some(c) = self.composer.as_mut() {
                c.last_saved = Some(now());
            }
        }
    }

    pub(crate) fn cancel_send(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        let _opening = self.store.edit_draft(&id);
        match self.store.cancel_send(&self.account.id, &id) {
            Ok(draft) => {
                self.outbox_selected = None;
                self.outbox_preview = None;
                self.view = MailboxView::Kind(LabelKind::Drafts);
                self.reload_mail(cx);
                self.open_composer(draft, window, cx);
                if let Some(c) = self.composer.as_mut() {
                    c.last_saved = Some(now());
                }
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Warning, e.to_string()),
        }
    }

    /// "Send again" on an uncertain or failed Outbox item: a fresh attempt, now.
    pub(crate) fn resend_draft(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        match self.store.resend(&self.account.id, &id) {
            Ok(draft) => {
                self.reload_mail(cx);
                self.notify_owner(cx);
                self.sync_account(draft.account_id, window, cx);
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Warning, e.to_string()),
        }
    }

    /// "Discard" on an uncertain or failed Outbox item: the draft and its send are dropped.
    pub(crate) fn discard_send(&mut self, id: DraftId, window: &mut Window, cx: &mut Context<Self>) {
        match self.store.discard_send(&self.account.id, &id) {
            Ok(()) => {
                self.outbox_selected = None;
                self.outbox_preview = None;
                self.reload_mail(cx);
                self.notify_owner(cx);
                if self.is_message_window() {
                    window.remove_window();
                }
            }
            Err(e) => crate::ui::toast(window, cx, crate::notify::Level::Warning, e.to_string()),
        }
    }

    // ------------------------------------------------------------- settings

    fn set_appearance(&mut self, pref: AppearancePreference, window: &mut Window, cx: &mut Context<Self>) {
        self.appearance = pref;
        cx.set_global(AppearanceGlobal(pref));
        self.save_setting(SETTING_APPEARANCE, &pref);
        theme::apply_preference(pref, theme::system_appearance(window.appearance()), cx);
        cx.notify();
    }

    pub(crate) fn toggle_section(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.collapsed_sections.remove(key) {
            self.collapsed_sections.insert(key.to_owned());
        }
        let list: Vec<&String> = self.collapsed_sections.iter().collect();
        self.save_setting("sidebar.collapsed", &list);
        cx.notify();
    }

    fn toggle_density(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.density = match self.density {
            Density::Comfortable => Density::Compact,
            Density::Compact => Density::Comfortable,
        };
        self.save_setting("density", &self.density);
        cx.notify();
    }

    pub(crate) fn remap_selection_for_grouping(
        &mut self,
        prev_selected: Option<ConversationRef>,
        prev_msg_id: Option<MessageId>,
        cx: &mut Context<Self>,
    ) {
        let grouped = self.prefs.group_by_conversation;
        let candidate = prev_selected.and_then(|prev| {
            if grouped {
                let c = ConversationRef {
                    account_id: prev.account_id,
                    id: prev.id,
                    message_id: None,
                };
                self.conversations.iter().any(|row| self.row_ref(row) == c).then_some(c)
            } else {
                prev_msg_id
                    .map(|mid| ConversationRef {
                        account_id: prev.account_id.clone(),
                        id: prev.id.clone(),
                        message_id: Some(mid),
                    })
                    .filter(|c| self.conversations.iter().any(|row| self.row_ref(row) == *c))
                    .or_else(|| {
                        self.conversations
                            .iter()
                            .find(|row| row.account_id == prev.account_id && row.id == prev.id)
                            .map(|row| self.row_ref(row))
                    })
            }
        });
        let next = candidate.or_else(|| self.conversations.first().map(|c| self.row_ref(c)));
        self.set_selected(next);
        self.load_thread(cx);
    }

    pub(crate) fn set_group_by_conversation(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs.group_by_conversation == enabled {
            return;
        }
        let prev_selected = self.selected.clone();
        let prev_msg_id = prev_selected
            .as_ref()
            .and_then(|s| s.message_id.clone())
            .or_else(|| self.thread.last().map(|m| m.id.clone()))
            .or_else(|| self.selected_summary().map(|s| s.latest_message_id.clone()));
        self.prefs.group_by_conversation = enabled;
        self.unread_selection = None;
        self.marked.clear();
        self.expanded.clear();
        self.header_expanded.clear();
        self.mark_all_counts_stale();
        if !self.is_message_window() {
            self.refresh_mail();
            self.remap_selection_for_grouping(prev_selected, prev_msg_id, cx);
            self.fetch_conversation_extras(window, cx);
        }
        self.save_prefs(cx);
        if !self.is_message_window() && self.prefs.mark_as_read == MarkAsRead::AfterDelay {
            if let Some(acct) = self.thread.first().map(|m| m.account_id.clone()) {
                let unread: Vec<MessageId> = self.thread.iter().filter(|m| !m.is_read).map(|m| m.id.clone()).collect();
                if !unread.is_empty() {
                    self.schedule_mark_open_read_after_delay(acct, unread, window, cx);
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_group_by_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_group_by_conversation(!self.prefs.group_by_conversation, window, cx);
    }

    fn set_reading_pane(&mut self, placement: ReadingPane, cx: &mut Context<Self>) {
        self.reading_pane = placement;
        self.save_setting("reading_pane", &placement);
        cx.notify();
    }

    fn set_online(&mut self, online: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.sample.set_online(online);
        let sample_ids: Vec<AccountId> = self.accounts.iter().filter(|a| a.provider == ProviderKind::Sample).map(|a| a.id.clone()).collect();
        for id in sample_ids {
            if online {
                self.sync_account(id, window, cx);
            } else {
                let _ = self.store.set_sync_state(&id, &SyncState::Offline, None);
            }
        }
        self.reload(cx);
    }

    // ------------------------------------------------------------------ sync

    /// Syncs the active account (manual: ignores the retry pause).

    /// The Sync button: every account syncs now (ignoring retry pauses) and checks all its
    /// folders and messages against the server, repairing whatever drifted.
    pub(crate) fn sync_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_detached() {
            if let Some(owner) = self.live_window_owner(cx) {
                let parent = owner.parent;
                owner.window.update(cx, |_, window, cx| parent.update(cx, |this, cx| this.sync_now(window, cx))).ok();
            } else {
                crate::lifecycle::with_sync_owner(cx, |this, window, cx| this.sync_now(window, cx));
            }
            return;
        }
        let active = self.account.id.clone();
        let ids: Vec<AccountId> = self.accounts.iter().map(|a| a.id.clone()).collect();
        self.sync_all_subscriptions(true, cx);
        for id in &ids {
            self.sync_caldav_account(id.clone(), true, cx);
        }
        for id in ids {
            self.verify_pending.insert(id.clone());
            self.next_retry.remove(&id);
            if id == active || self.connected(&id) {
                self.verify_announce.insert(id.clone());
                self.sync_account(id, window, cx);
            }
        }
    }

    /// Syncs every reachable account that is not in a retry pause. One account never
    /// blocks another.
    pub(crate) fn sync_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Only the main window syncs; composer and folder windows hand the request over.
        if self.is_detached() {
            if let Some(owner) = self.live_window_owner(cx) {
                let parent = owner.parent;
                owner.window.update(cx, |_, window, cx| parent.update(cx, |this, cx| this.sync_all(window, cx))).ok();
            } else {
                crate::lifecycle::with_sync_owner(cx, |this, window, cx| this.sync_all(window, cx));
            }
            return;
        }
        self.expire_idle_sessions(window, cx);
        self.sync_all_subscriptions(false, cx);
        for id in self.accounts.iter().map(|a| a.id.clone()).collect::<Vec<_>>() {
            self.sync_caldav_account(id, false, cx);
        }
        let now_ms = now();
        let ids: Vec<AccountId> = self
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .filter(|id| self.connected(id) && self.next_retry.get(id).is_none_or(|t| *t <= now_ms))
            .collect();
        for id in ids {
            self.sync_account(id, window, cx);
        }
    }

    pub(crate) fn sync_account(&mut self, id: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        // Detached windows share the providers but not the single-flight sync state, so a
        // sync started here could run twice at once.
        if self.sync_through_owner(&id, Duration::ZERO, window, cx) {
            return;
        }
        if self.providers_loading.contains(&id) || self.removing_accounts.contains(&id) {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == id).cloned() else { return };
        let Some(bundle) = self.providers.get(&id).cloned() else {
            let _ = self.store.set_sync_state(&id, &SyncState::SignInRequired, None);
            self.reload_mail(cx);
            self.refresh_settings_cache();
            return;
        };
        if self.syncing.contains_key(&id) {
            self.sync_requested.insert(id);
            return;
        }
        let generation = self.provider_generation.get(&id).copied().unwrap_or(0);
        self.syncing.insert(id.clone(), generation);
        self.sync_requested.remove(&id);
        let verify = self.verify_pending.remove(&id);
        let store = self.store.clone();
        let first_download = store.message_count(&id).unwrap_or(0) == 0;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let outcome: Option<SyncOutcome> = spawn_blocking_async(run_sync(store, bundle.mail, bundle.calendar, account.clone(), verify)).await;
            let finished = this.update_in(cx, |this, window, cx| {
                crate::watchdog::mark("sync finished");
                if this.syncing.get(&account.id) == Some(&generation) {
                    this.syncing.remove(&account.id);
                }
                let still_exists = this.accounts.iter().any(|a| a.id == account.id) && !this.removing_accounts.contains(&account.id);
                let current_gen = this.provider_generation.get(&account.id).copied().unwrap_or(0);
                // Discard stale outcomes from before a sign-out, re-sign-in, or account removal.
                if !still_exists || current_gen != generation {
                    cx.notify();
                    return;
                }
                let Some(outcome) = outcome else {
                    cx.notify();
                    return;
                };
                match &outcome.state {
                    Some(SyncState::UpToDate) => {
                        this.retry_attempts.remove(&account.id);
                        this.next_retry.remove(&account.id);
                    }
                    Some(SyncState::SyncFailed(_)) | Some(SyncState::Paused(_)) => {
                        let attempts = this.retry_attempts.entry(account.id.clone()).or_insert(0);
                        *attempts += 1;
                        // A quota stop lifts when the provider's minute is over; nothing is
                        // lost meanwhile, so retry then rather than backing off further.
                        let base = if outcome.rate_limited { 65 } else { overlook_provider::backoff_seconds(*attempts).max(15) };
                        this.next_retry.insert(account.id.clone(), now() + (base as i64) * 1000);
                    }
                    _ => {}
                }
                if matches!(outcome.state, Some(SyncState::SignInRequired)) {
                    let wording = match account.provider {
                        ProviderKind::Imap | ProviderKind::Pop3 if this.oauth_issuer(&account.id).is_some() => providers::MICROSOFT_SIGN_IN_WORDING,
                        ProviderKind::Imap | ProviderKind::Pop3 => providers::PASSWORD_NEEDED_WORDING,
                        _ => "Sign in again to continue syncing. Your local drafts are safe.",
                    };
                    this.provider_issues.insert(account.id.clone(), wording.into());
                    // Rejected credentials are never retried automatically: repeated failed
                    // logins would look like a brute-force attempt to the provider and can
                    // lock the account. Syncing resumes only after the user signs in again.
                    if account.provider != ProviderKind::Sample && this.providers.remove(&account.id).is_some() {
                        tracing::info!(target: "overlook::signin", account = %account.id.0, "credentials rejected; automatic sync stopped until the user signs in again");
                        this.refresh_idle_watchers();
                    }
                }
                this.mark_counts_stale([account.id.clone()]);
                if account.id == this.account.id {
                    this.reload(cx);
                } else {
                    if !this.is_message_window() {
                        this.reload_account_labels();
                        this.refresh_account_counts(cx);
                    }
                    if this.all_inboxes_active() || this.other_indexes.contains_key(&account.id) {
                        this.rebuild_other_account_index(account.id.clone(), cx);
                    }
                    if this.module == Module::Calendar || this.cal_filter_includes(&account.id) {
                        this.reload_calendar();
                    }
                    this.refresh_other_contacts_for(account.id.clone(), cx);
                    this.refresh_settings_cache();
                    cx.notify();
                }
                this.reload_folder_windows([account.id.clone()], cx);
                if verify && !outcome.verified {
                    // Offline or failed before the check ran: check on the next sync instead.
                    this.verify_pending.insert(account.id.clone());
                } else if verify && this.verify_announce.remove(&account.id) {
                    if outcome.repaired > 0 {
                        let n = outcome.repaired;
                        crate::ui::toast(window, cx, crate::notify::Level::Info, format!("Sync check fixed {n} {} in {}.", if n == 1 { "item" } else { "items" }, this.account_name(&account.id)));
                    } else if account.id == this.account.id {
                        // Only a compared list proves the store matches; other providers just synced.
                        let message = if outcome.compared { format!("{} is in sync with the server.", this.account_name(&account.id)) } else { format!("Synced {}.", this.account_name(&account.id)) };
                        crate::ui::toast(window, cx, crate::notify::Level::Success, message);
                    }
                }
                if outcome.draft_conflicts > 0 {
                    crate::ui::toast(window, cx, crate::notify::Level::Warning, "A draft changed on another device. Your work was preserved; review Drafts and the Outbox before sending.");
                }
                if matches!(outcome.state, Some(SyncState::UpToDate)) && account.id == this.account.id {
                    this.prefetch_attachments(cx);
                }
                if first_download && outcome.downloaded > 0 {
                    crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Downloaded {} recent messages for {}.", outcome.downloaded, account.email));
                }
                for subject in &outcome.sent {
                    crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Sent: {subject}"));
                }
                for subject in &outcome.uncertain {
                    crate::ui::toast(
                        window,
                        cx,
                        crate::notify::Level::Warning,
                        format!("The connection dropped while sending “{subject}”. Overlook will check whether it arrived before trying again."),
                    );
                }
                for what in &outcome.failed {
                    crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t sync: {what}"));
                }
                let more_pending = this.store.pending_count(&account.id).unwrap_or(0) > 0;
                let paused = this.next_retry.get(&account.id).is_some_and(|t| *t > now());
                // A download that used its slice continues at once; the provider's quota budget
                // paces it, and the user's changes go out between slices.
                if !paused && (this.sync_requested.contains(&account.id) || outcome.more_to_download || (more_pending && !outcome.stopped_offline && outcome.applied > 0)) {
                    this.sync_account(account.id.clone(), window, cx);
                }
            });
            if finished.is_err() {
                // The sync ran on the Store even if its originating window closed.
                // Clear the retained view's state and let a surviving window pick up
                // any request that arrived during that pass.
                this.update(cx, |this, cx| {
                    if this.syncing.get(&account.id) == Some(&generation) {
                        this.syncing.remove(&account.id);
                        if verify {
                            this.verify_pending.insert(account.id.clone());
                        }
                        if this.sync_requested.remove(&account.id) {
                            cx.defer(move |cx| crate::lifecycle::with_sync_owner(cx, |this, window, cx| {
                                this.sync_account(account.id, window, cx);
                            }));
                        }
                    }
                }).ok();
            }
        })
        .detach();
    }

    // ---------------------------------------------------------------- actions

    fn on_compose(&mut self, _: &Compose, window: &mut Window, cx: &mut Context<Self>) {
        // In Contacts, Ctrl+N starts a new contact rather than a message.
        if self.module == Module::Contacts {
            self.start_new_contact(None, window, cx);
            return;
        }
        self.compose_new(window, cx);
    }
    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        // Ctrl+K in the composer body inserts a link, as in Gmail and Outlook.
        if self.composer_body_focused(window, cx) {
            self.format_link(window, cx);
            return;
        }
        if self.module == Module::Calendar { self.open_palette(window, cx); return; }
        if self.is_message_window() && self.in_main_window(cx, |this, window, cx| this.on_focus_search(&FocusSearch, window, cx)) {
            return;
        }
        let input = if self.module == Module::Contacts { self.contact_search.clone() } else { self.search_input.clone() };
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
    }
    fn on_command_palette(&mut self, _: &OpenCommandPalette, window: &mut Window, cx: &mut Context<Self>) {
        // Ctrl+K in the composer body inserts a link, as in Gmail and Outlook.
        if self.composer_body_focused(window, cx) {
            self.format_link(window, cx);
            return;
        }
        if self.palette.is_some() {
            self.close_palette(window, cx);
        } else {
            self.open_palette(window, cx);
        }
    }
    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() {
            self.close_palette(window, cx);
        } else if self.snooze_modal.is_some() {
            self.close_snooze_modal(window, cx);
        } else if self.folder_prompt.is_some() {
            self.close_folder_prompt(window, cx);
        } else if self.history.is_some() {
            self.close_history(window, cx);
        } else if self.account_setup.is_some() {
            self.close_account_setup(window, cx);
        } else if self.adding_account.is_some() {
            self.close_add_account(window, cx);
        } else if self.quick_look.is_some() {
            self.quick_look = None;
            cx.notify();
        } else if self.cal_subscription_modal.is_some() {
            if !self
                .cal_subscription_modal
                .as_ref()
                .is_some_and(|m| m.busy)
            {
                self.close_subscription_modal(window, cx);
            }
        } else if self.settings.is_some() {
            if !self.cancel_recording_shortcut(cx) && !self.clear_settings_search(window, cx) {
                self.close_settings(window, cx);
            }
        } else if self.composer.is_some() {
            self.close_composer(window, cx);
        } else if self.is_message_window() {
            if self.prepare_composer_window_close(window, cx) {
                window.remove_window();
            }
        } else if self.contact_form.is_some() {
            self.cancel_contact_form(cx);
        } else if self.new_event.is_some() {
            self.cancel_new_event(window, cx);
        } else if self.cal_scope_prompt.is_some() {
            self.cal_scope_prompt = None;
            cx.notify();
        } else if self.event_in_modal().is_some() {
            self.close_event_details(window, cx);
        } else if !self.marked.is_empty() {
            self.marked.clear();
            cx.notify();
        } else if self.search_autocomplete.open {
            self.close_search_autocomplete(cx);
        } else if !self.search_query.is_empty() {
            self.close_search_autocomplete(cx);
            self.set_search(String::new(), window, cx);
            let input = self.search_input.clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
            self.list_focus.focus(window, cx);
        } else {
            self.focus_current_module(window, cx);
        }
    }
    fn on_format_bold(&mut self, _: &FormatBold, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_wrap("**", window, cx) } else { cx.propagate() }
    }
    fn on_format_italic(&mut self, _: &FormatItalic, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_wrap("*", window, cx) } else { cx.propagate() }
    }
    fn on_format_strike(&mut self, _: &FormatStrike, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_wrap("~~", window, cx) } else { cx.propagate() }
    }
    fn on_format_code(&mut self, _: &FormatCode, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_wrap("`", window, cx) } else { cx.propagate() }
    }
    fn on_format_bullets(&mut self, _: &FormatBullets, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_lines(composer::LinePrefix::Bullet, window, cx) } else { cx.propagate() }
    }
    fn on_format_numbers(&mut self, _: &FormatNumbers, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_lines(composer::LinePrefix::Number, window, cx) } else { cx.propagate() }
    }
    fn on_format_quote(&mut self, _: &FormatQuote, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer_body_focused(window, cx) { self.format_lines(composer::LinePrefix::Quote, window, cx) } else { cx.propagate() }
    }
    fn on_toggle_preview(&mut self, _: &TogglePreview, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() { self.toggle_preview(window, cx) } else { cx.propagate() }
    }
    fn on_send(&mut self, _: &SendMessage, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() {
            self.send_composer(window, cx);
        }
    }
    fn on_reply(&mut self, _: &Reply, window: &mut Window, cx: &mut Context<Self>) {
        self.reply_default(window, cx);
    }
    fn on_open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            self.close_settings(window, cx);
        } else {
            self.open_settings(SettingsPage::General, window, cx);
        }
    }

    /// Rebuilds Gmail and IMAP providers off the UI thread so a new download size applies,
    /// and re-lists the mailboxes.
    pub(crate) fn rebuild_providers_for_download_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::set_inbox_limit(self.prefs.inbox_messages as usize);
        let jobs: Vec<_> = self
            .accounts
            .iter()
            .filter(|a| matches!(a.provider, ProviderKind::Gmail | ProviderKind::Imap))
            .map(|a| {
                let live_ms = self.providers.get(&a.id).and_then(|p| p.microsoft.clone());
                let gen = self.provider_generation.get(&a.id).copied().unwrap_or(0);
                (a.clone(), live_ms, gen)
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let store = self.store.clone();
        let sample = self.sample.clone();
        cx.spawn_in(window, async move |this, cx| {
            let rebuilt = spawn_blocking_io(move || {
                jobs.into_iter()
                    .map(|(a, live_ms, gen)| {
                        let live = live_ms.zip(store.servers(&a.id).ok().flatten());
                        let bundle = match live {
                            Some((session, servers)) => Ok(providers::microsoft_providers(&a, servers, session)),
                            None => providers::providers_for(&a, &sample, &store),
                        };
                        let _ = store.set_setting(&format!("download_coverage:{}", a.id.0), &0u32);
                        (a.id, gen, bundle.ok())
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let _ = this.update_in(cx, |this, window, cx| {
                for (id, gen, bundle) in rebuilt {
                    let still_exists = this.accounts.iter().any(|a| a.id == id) && !this.removing_accounts.contains(&id);
                    let current_gen = this.provider_generation.get(&id).copied().unwrap_or(0);
                    if still_exists && current_gen == gen {
                        if let Some(bundle) = bundle {
                            this.bump_provider_generation(&id);
                            this.providers.insert(id, bundle);
                        }
                    }
                }
                this.refresh_idle_watchers();
                this.sync_all(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts an `IDLE` thread for every IMAP account that has a provider and stops the
    /// ones whose account or provider went away. A provider rebuilt with new settings gets a
    /// fresh thread (the old one is dropped, which shuts its socket). Idempotent.
    pub(crate) fn refresh_idle_watchers(&mut self) {
        let wanted: HashMap<AccountId, Arc<overlook_provider::imap::ImapProvider>> = self.providers.iter().filter_map(|(id, p)| p.imap.clone().map(|imap| (id.clone(), imap))).collect();
        self.idle_watchers.retain(|id, _| wanted.contains_key(id));
        for (id, provider) in wanted {
            let tag = Arc::as_ptr(&provider) as usize;
            let stale = self.idle_watchers.get(&id).is_some_and(|w| w.tag() != tag);
            if stale {
                self.idle_watchers.remove(&id);
            }
            if self.idle_watchers.contains_key(&id) {
                continue;
            }
            let events = self.idle_events.clone();
            let account = id.clone();
            let watcher = provider.idle_watcher(move |event| {
                if event == overlook_provider::imap::idle::IdleEvent::Changed {
                    let _ = events.send(account.clone());
                }
            });
            self.idle_watchers.insert(id, watcher.with_tag(tag));
        }
    }

    /// Turns `IDLE` reports into syncs of the account that changed. Runs for the window's
    /// lifetime; the channel wakes the task, so nothing polls.
    fn watch_idle_events(&mut self, mut events: tokio::sync::mpsc::UnboundedReceiver<AccountId>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(id) = events.recv().await {
                let alive = this.update_in(cx, |this, window, cx| {
                    if this.connected(&id) {
                        this.next_retry.remove(&id);
                        this.sync_account(id, window, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
    fn on_reply_all(&mut self, _: &ReplyAll, window: &mut Window, cx: &mut Context<Self>) {
        self.reply(DraftKind::ReplyAll, window, cx);
    }
    fn on_forward(&mut self, _: &Forward, window: &mut Window, cx: &mut Context<Self>) {
        self.reply(DraftKind::Forward, window, cx);
    }
    fn on_next(&mut self, _: &NextConversation, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, window, cx);
    }
    fn on_prev(&mut self, _: &PrevConversation, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, window, cx);
    }
    fn on_archive(&mut self, _: &ArchiveSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.offline_active() {
            return; // Offline folders have no Inbox or Archive.
        }
        let by_account = self.target_message_ids_by_account();
        let (in_trash, in_inbox) = self.removal_state();
        if in_trash || !in_inbox {
            self.move_to_inbox_by_account(by_account, window, cx);
        } else {
            self.archive_by_account(by_account, window, cx);
        }
    }
    fn on_trash(&mut self, _: &TrashSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.offline_active() {
            // No Trash on this computer: deleting is for good, after asking.
            return self.on_delete_forever(&DeleteForeverSelected, window, cx);
        }
        if self.removal_state().0 {
            return; // Already in Trash: the toolbar and menu say Restore instead.
        }
        let by_account = self.target_message_ids_by_account();
        self.trash_by_account(by_account, window, cx);
    }
    fn on_toggle_star(&mut self, _: &ToggleStar, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_empty() && !self.thread.is_empty() {
            if self.selected.as_ref().and_then(|s| s.message_id.as_ref()).is_some() {
                let m = &self.thread[0];
                self.set_starred_for(m.account_id.clone(), vec![m.id.clone()], !m.is_starred, window, cx);
                return;
            }
            // The open conversation (a message window may hold just one of its messages).
            let acct = self.thread[0].account_id.clone();
            let mut conversations: Vec<ConversationId> = self.thread.iter().map(|m| m.conversation_id.clone()).collect();
            conversations.dedup();
            let index = self.index_for(&acct);
            let starred = conversations
                .iter()
                .flat_map(|c| index.map(|idx| idx.message_ids_in(c)).unwrap_or_default())
                .any(|id| index.and_then(|idx| idx.message(&id)).is_some_and(|m| m.is_starred))
                || self.thread.iter().any(|m| m.is_starred);
            let mut ids = index
                .map(|idx| idx.star_targets(&conversations, &self.star_view(), !starred))
                .unwrap_or_default();
            if ids.is_empty() {
                // Not in this window's index: act on the messages shown.
                ids = if starred { self.thread.iter().filter(|m| m.is_starred).map(|m| m.id.clone()).collect() } else { self.thread.iter().max_by_key(|m| m.date).map(|m| m.id.clone()).into_iter().collect() };
            }
            if !ids.is_empty() {
                self.set_starred_for(acct, ids, !starred, window, cx);
            }
            return;
        }
        let starred = self.selection_state().all_starred;
        let conversations = self.target_conversations();
        self.star_conversations(conversations, !starred, window, cx);
    }
    fn on_toggle_read(&mut self, _: &ToggleRead, window: &mut Window, cx: &mut Context<Self>) {
        let unread_any = if self.marked.is_empty() { self.thread.iter().any(|m| !m.is_read) } else { self.selection_state().any_unread };
        let by_account = self.target_message_ids_by_account();
        for (acct, ids) in by_account {
            self.set_read_for(&acct, ids, unread_any, window, cx);
        }
    }
    fn on_extend_next(&mut self, _: &ExtendSelectionNext, window: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection(1, window, cx);
    }
    fn on_extend_prev(&mut self, _: &ExtendSelectionPrev, window: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection(-1, window, cx);
    }
    fn on_select_all(&mut self, _: &SelectAllConversations, window: &mut Window, cx: &mut Context<Self>) {
        self.select_all_conversations(window, cx);
    }
    fn on_move_selected(&mut self, _: &MoveSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.module == Module::Mail && !self.target_message_ids().is_empty() {
            self.open_move_palette(window, cx);
        }
    }
    /// Shift-Delete: deletes the selected rows from the server for good, skipping Trash,
    /// after asking. Only the messages this view shows go, so a row in Trash cannot take
    /// the rest of its conversation out of the Inbox.
    pub(crate) fn on_delete_forever(&mut self, _: &DeleteForeverSelected, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_delete_forever_selected() {
            crate::ui::toast(window, cx, crate::notify::Level::Info, "This account can only move mail to Trash.");
            return;
        }
        let targets = self.target_conversations();
        let delete_view = if self.is_message_window() {
            email_modal::delete_forever_view(&self.view, &self.thread, &self.labels)
        } else if self.all_inboxes_active() {
            MailboxView::Kind(LabelKind::Inbox)
        } else {
            self.view.clone()
        };
        let mut by_account: std::collections::BTreeMap<AccountId, Vec<MessageId>> = std::collections::BTreeMap::new();
        for c in &targets {
            let ids = self.visible_message_ids_in(c, &delete_view);
            if !ids.is_empty() {
                by_account.entry(c.account_id.clone()).or_default().extend(ids);
            }
        }
        let total_ids: usize = by_account.values().map(Vec::len).sum();
        if total_ids == 0 {
            return;
        }
        let what = match (targets.len(), total_ids) {
            (1, 1) => "this message".to_owned(),
            (1, n) => format!("the {n} messages in this conversation"),
            (k, n) if !self.prefs.group_by_conversation && k == n => format!("the {n} selected messages"),
            (k, n) => format!("the {n} messages in these {k} conversations"),
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Permanently delete {what}?"),
            Some(if self.offline_active() {
                "They are deleted from this computer, the only place they are kept. This can’t be undone."
            } else {
                "They are removed from the server now, not moved to Trash. This can’t be undone."
            }),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // The prompt was open a while: delete only what is still there, in each owning account.
                let mut total_deleted = 0usize;
                let next = this.neighbour_after_removal_of(&targets);
                for (acct, ids) in by_account {
                    let ids: Vec<MessageId> = ids
                        .into_iter()
                        .filter(|id| this.index_for(&acct).and_then(|idx| idx.message(id)).is_some())
                        .collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let n = ids.len();
                    total_deleted += n;
                    if this.is_offline(&acct) {
                        // Their files go from disk once the deletion is written.
                        this.doom_offline_files(&ids);
                    }
                    this.apply_local_for(&acct, overlook_store::LocalChange::DeleteForever { message_ids: ids, folder: None }, window, cx);
                    let title = if n == 1 { "Permanently deleted a message".to_owned() } else { format!("Permanently deleted {n} messages") };
                    this.record(acct, title, "Skipped Trash".into(), overlook_store::Reversal::None, None, window, cx);
                }
                if total_deleted == 0 {
                    return;
                }
                this.clear_marked();
                this.select_after_removal(next, window, cx);
                let title = if total_deleted == 1 { "Permanently deleted a message".to_owned() } else { format!("Permanently deleted {total_deleted} messages") };
                crate::ui::toast(window, cx, crate::notify::Level::Success, format!("{title}."));
            });
        })
        .detach();
    }
    fn on_open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(latest) = self.thread.iter().max_by_key(|m| m.date) {
            let id = latest.id.clone();
            self.expanded.insert(id);
            cx.notify();
        } else if self.selected.is_none() {
            self.move_selection(1, window, cx);
        }
    }
    fn on_sync_now(&mut self, _: &SyncNow, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_now(window, cx);
    }
    /// F2 renames the open folder, when it is one of the account's own folders.
    fn on_rename_folder(&mut self, _: &RenameFolder, window: &mut Window, cx: &mut Context<Self>) {
        if self.folder_prompt.is_some() {
            return;
        }
        if let Some(label) = self.renamable_open_folder() {
            self.open_folder_prompt(self.account.id.clone(), folder_manage::FolderPromptMode::Rename { label }, window, cx);
        }
    }
    /// The open folder, when it is one of the account's own folders that can be renamed.
    pub(crate) fn renamable_open_folder(&self) -> Option<Label> {
        let MailboxView::Label(id) = &self.view else { return None };
        (self.module == Module::Mail && self.manages_folders(&self.account.id)).then(|| self.user_label(&self.account.id, id)).flatten()
    }
    fn on_switch_mail(&mut self, _: &SwitchToMail, window: &mut Window, cx: &mut Context<Self>) {
        self.set_module(Module::Mail, window, cx);
    }
    fn on_switch_contacts(&mut self, _: &SwitchToContacts, window: &mut Window, cx: &mut Context<Self>) {
        self.set_module(Module::Contacts, window, cx);
    }
    fn on_switch_calendar(&mut self, _: &SwitchToCalendar, window: &mut Window, cx: &mut Context<Self>) {
        self.set_module(Module::Calendar, window, cx);
    }
    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() || self.account_setup.is_some() || self.palette.is_some() {
            return;
        }
        self.toggle_sidebar(cx);
    }
    /// The single-letter calendar shortcuts (T, D, W, M, A, arrows) must not fire while the
    /// user is typing in the event editor. Propagating lets the keystroke reach the text field.
    fn typing_in_event_editor(&self, window: &Window, cx: &App) -> bool {
        let Some(editor) = &self.new_event else { return false };
        editor.title.read(cx).focus_handle(cx).is_focused(window)
            || editor.date.read(cx).focus_handle(cx).is_focused(window)
            || editor.end_date.read(cx).focus_handle(cx).is_focused(window)
            || editor.start.read(cx).focus_handle(cx).is_focused(window)
            || editor.end.read(cx).focus_handle(cx).is_focused(window)
            || editor.location.read(cx).focus_handle(cx).is_focused(window)
            || editor.guests.read(cx).focus_handle(cx).is_focused(window)
            || editor.description.read(cx).focus_handle(cx).is_focused(window)
    }
    fn on_cal_prev(&mut self, _: &CalendarPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.cal_step(-1, cx);
    }
    fn on_cal_next(&mut self, _: &CalendarNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.cal_step(1, cx);
    }
    fn on_cal_today(&mut self, _: &CalendarToday, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.cal_today(cx);
    }
    fn on_cal_day(&mut self, _: &CalendarDay, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.set_cal_view(CalView::Day, cx);
    }
    fn on_cal_week(&mut self, _: &CalendarWeek, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.set_cal_view(CalView::Week, cx);
    }
    fn on_cal_agenda(&mut self, _: &CalendarAgenda, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.set_cal_view(CalView::Agenda, cx);
    }
    fn on_cal_delete_selected(&mut self, _: &CalendarDeleteSelected, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cal_focus.is_focused(window) || self.typing_in_event_editor(window, cx) || self.module != Module::Calendar {
            return cx.propagate();
        }
        if let Some(id) = self.cal_selected.clone() {
            self.request_delete_event(id, window, cx);
        }
    }
    fn on_cal_edit_selected(&mut self, _: &CalendarEditSelected, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cal_focus.is_focused(window) || self.typing_in_event_editor(window, cx) || self.module != Module::Calendar {
            return cx.propagate();
        }
        if let Some(id) = self.cal_selected.clone() {
            self.request_edit_event(id, window, cx);
        }
    }

    fn select_calendar_event(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.new_event.is_some() || !self.cal_focus.is_focused(window) {
            return cx.propagate();
        }
        let len = self.cal_events.len();
        if len == 0 { return; }
        let current = self.cal_selected.as_ref().and_then(|id| self.cal_events.iter().position(|e| &e.id == id));
        let next = match (current, forward) {
            (Some(i), true) => (i + 1).min(len - 1),
            (Some(i), false) => i.saturating_sub(1),
            (None, true) => 0,
            (None, false) => len - 1,
        };
        self.cal_selected = Some(self.cal_events[next].id.clone());
        self.reset_detail_scroll();
        cx.notify();
    }
    fn on_cal_select_next(&mut self, _: &CalendarSelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.select_calendar_event(true, window, cx);
    }
    fn on_cal_select_previous(&mut self, _: &CalendarSelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        self.select_calendar_event(false, window, cx);
    }
    fn on_cal_month(&mut self, _: &CalendarMonth, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing_in_event_editor(window, cx) {
            return cx.propagate();
        }
        self.set_cal_view(CalView::Month, cx);
    }
    fn on_new_event(&mut self, _: &NewEventAction, window: &mut Window, cx: &mut Context<Self>) {
        self.set_module(Module::Calendar, window, cx);
        self.start_new_event(window, cx);
    }

    fn on_save_calendar_event(&mut self, _: &SaveCalendarEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.module == Module::Calendar && self.new_event.is_some() && self.settings.is_none() {
            self.save_new_event(window, cx);
        } else {
            cx.propagate();
        }
    }

    // ---------------------------------------------------------------- header

    // ------------------------------------------------------------ status bar

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let status = &self.status;
        let is_sample = self.is_sample(&self.account.id);
        let online = self.sample.is_online();
        let queued = self.queued_downloads;
        let catching_up = |text: &str| if queued > 0 { format!("{text} {} left to download.", messages_phrase(queued)) } else { text.to_owned() };
        let (dot, state_text) = match &status.state {
            _ if self.offline_active() => (p.muted, "Offline folders · kept only on this computer".to_owned()),
            SyncState::UpToDate if queued > 0 => (p.accent, format!("Downloading {}…", messages_phrase(queued))),
            SyncState::UpToDate => (p.success, "Up to date".to_owned()),
            SyncState::Syncing if queued > 0 => (p.accent, format!("Downloading {}…", messages_phrase(queued))),
            SyncState::Syncing => (p.accent, "Syncing your changes…".to_owned()),
            SyncState::Paused(reason) => (p.accent, catching_up(reason)),
            SyncState::Offline => (p.muted, status.state.sentence(status.pending_operations)),
            SyncState::SignInRequired => (p.warning, status.state.sentence(0)),
            SyncState::SyncFailed(reason) => (p.warning, format!("Sync failed: {reason}")),
        };
        let last = status.last_successful_sync.filter(|_| !self.offline_active()).map(|ts| {
            let (date, t, _) = overlook_core::time::civil_in_zone(ts, &self.time_zone);
            let (today, _, _) = overlook_core::time::civil_in_zone(now(), &self.time_zone);
            // A sync from another day says which day, so an old one doesn't pass for today's.
            if date == today {
                format!("Last synced {}", format_clock(t))
            } else {
                format!("Last synced {} {}, {}", overlook_core::time::MONTHS_SHORT[(date.month as usize).saturating_sub(1) % 12], date.day, format_clock(t))
            }
        });
        let unread = self.rows_unread.get();
        let center = if self.view == MailboxView::Kind(LabelKind::Drafts) {
            format!("{} draft{}", self.drafts.len(), if self.drafts.len() == 1 { "" } else { "s" })
        } else if self.view == MailboxView::Kind(LabelKind::Outbox) {
            format!("{} waiting to send", self.outbox.len())
        } else {
            format!(
                "{} conversation{} · {} unread",
                self.conversations.len(),
                if self.conversations.len() == 1 { "" } else { "s" },
                unread
            )
        };
        let this = cx.entity().downgrade();

        h_flex()
            .items_center()
            .h(px(32.))
            .px(px(14.))
            .gap(px(12.))
            .bg(p.background)
            .border_t_1()
            .border_color(p.divider)
            .text_size(crate::ui::ui_px(12.))
            .text_color(p.muted)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(7.))
                    .min_w(px(260.))
                    .child(div().size(px(7.)).rounded_full().bg(dot))
                    .child(state_text)
                    .when(status.pending_operations > 0 && status.state != SyncState::Offline, |d| {
                        d.child(chip(format!("{} pending", status.pending_operations), &p))
                    })
                    .children(last.map(|l| div().text_color(p.muted).child(format!("· {l}")))),
            )
            .child(div().flex_1())
            .child(center)
            .child(div().flex_1())
            .child(
                h_flex()
                    .items_center()
                    .gap(px(10.))
                    .child(if self.all_inboxes_active() {
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(icon("inbox").size(px(14.)).text_color(p.muted))
                            .child(format!(
                                "All Inboxes · {} account{}",
                                self.accounts.len(),
                                if self.accounts.len() == 1 { "" } else { "s" }
                            ))
                    } else {
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .when(self.has_account(), |row| row.child(self.account_mark(&self.account).render(15., &p)))
                            .child(format!("{} · {}", self.account.provider.label(), self.account.email))
                    })
                    .when(is_sample, |row| {
                        row.child(
                            Switch::new("connection")
                                .checked(online)
                                .label(if online { "Connected" } else { "Disconnected" })
                                .tooltip("Simulated connection for the sample account")
                                .on_click(cx.listener(|this, checked: &bool, window, cx| this.set_online(*checked, window, cx))),
                        )
                    })
                    .when(is_sample, |row| row.child(
                        Button::new("dev-menu")
                            .ghost()
                            .xsmall()
                            .icon(icon("ellipsis").size(px(15.)))
                            .tooltip("Sample account tools")
                            .dropdown_menu(move |menu, _window, _cx| {
                                let a = this.clone();
                                let b = this.clone();
                                menu.label("Sample account")
                                    .item(PopupMenuItem::new("Sync now").on_click(move |_, window, cx| {
                                        let _ = a.update(cx, |this, cx| this.sync_now(window, cx));
                                    }))
                                    .item(PopupMenuItem::new("Drop the connection during the next send").on_click(move |_, window, cx| {
                                        let _ = b.update(cx, |this, cx| {
                                            this.sample.drop_next_send();
                                            crate::ui::toast(window, cx, crate::notify::Level::Info, "The next send will lose its connection after the server accepts it.");
                                        });
                                    }))
                            }),
                    )),
            )
    }

    /// Banner for an available update, its download, and the restart step.
    fn render_update_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.update_banner_visible() {
            return None;
        }
        let p = *cx.palette();
        let release = self.update.latest.clone()?;
        let version = release.version.clone();
        let url = release.html_url.clone();
        let (text, color): (String, Hsla) = match &self.update.phase {
            UpdatePhase::Idle | UpdatePhase::Checking => (format!("Overlook {version} is available."), p.accent),
            UpdatePhase::Downloading => {
                let pct = self.update.progress.as_ref().and_then(|p| p.fraction()).map(|f| format!(" {:.0}%", f * 100.)).unwrap_or_default();
                (format!("Downloading Overlook {version}…{pct}"), p.accent)
            }
            UpdatePhase::ReadyToRestart => (format!("Overlook {version} is installed. Restart to start using it."), p.success),
            UpdatePhase::TerminalOpened => ("Finish the update in the terminal window, then restart Overlook.".into(), p.accent),
            UpdatePhase::Failed(e) => (e.clone(), p.warning),
        };
        let phase = self.update.phase.clone();
        let update_label = if self.update.install == InstallKind::Mac {
            "Download update"
        } else if matches!(phase, UpdatePhase::Failed(_)) {
            "Try again"
        } else {
            "Update now"
        };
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
                .child(icon("arrow-down-to-line").size(px(16.)).text_color(color))
                .child(div().flex_1().truncate().child(text))
                .child(Button::new("update-notes").ghost().small().label("What’s new").on_click(move |_, _, cx| cx.open_url(&url)))
                .when(matches!(phase, UpdatePhase::Idle | UpdatePhase::Failed(_)), |row| {
                    row.child(Button::new("update-now").primary().small().label(update_label).on_click(cx.listener(|this, _, window, cx| this.start_update(window, cx))))
                        .child(Button::new("update-later").ghost().small().label("Later").on_click(cx.listener(|this, _, _w, cx| this.dismiss_update(cx))))
                })
                .when(matches!(phase, UpdatePhase::ReadyToRestart | UpdatePhase::TerminalOpened), |row| {
                    row.child(Button::new("update-restart").primary().small().label("Restart Overlook").on_click(|_, _, _| updater::restart()))
                }),
        )
    }

    /// Banner under the header for a sign-in in progress or an account that needs sign-in.
    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = *cx.palette();
        let (icon_name, text, action, color): (&str, String, Option<(&str, bool)>, Hsla) = if let Some(signin) = &self.signin {
            ("globe", format!("Finish signing in to {} in your browser. Overlook is waiting for the sign-in to complete.", signin.issuer), Some(("Cancel", false)), p.accent)
        } else if let Some(reason) = self.active_issue() {
            ("key-round", reason.clone(), Some((self.sign_in_again_label(), true)), p.warning)
        } else {
            return None;
        };
        let email = self.account.email.clone();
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
                .child(icon(icon_name).size(px(16.)).text_color(color))
                .child(div().flex_1().truncate().child(text))
                .children(action.map(|(label, sign_in)| {
                    Button::new("banner-action").small().label(label).on_click(cx.listener(move |this, _, window, cx| {
                        if sign_in {
                            this.sign_in_again(Some(email.clone()), window, cx);
                        } else {
                            this.cancel_sign_in(cx);
                        }
                    }))
                })),
        )
    }

    // ------------------------------------------------------------------ body

    pub(super) fn is_sidebar_collapsed(&self) -> bool {
        self.sidebar_collapsed.is_collapsed(self.module)
    }

    pub(super) fn reset_panes(&mut self, cx: &mut Context<Self>) {
        self.panes = cx.new(|_| ResizableState::default());
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let collapsed = self.sidebar_collapsed.toggle(self.module);
        if !collapsed {
            self.reset_panes(cx);
        }
        if !self.is_detached() {
            self.save_setting("panes.sidebar_collapsed", &self.sidebar_collapsed);
        }
        cx.notify();
    }

    fn schedule_pane_size_save(&mut self, cx: &mut Context<Self>) {
        self.pane_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let _ = this.update(cx, |this, _| {
                this.save_setting("panes.sidebar", &this.sidebar_width);
                this.save_setting("panes.list", &this.list_width);
                this.save_setting("panes.list_height", &this.list_height);
            });
        }));
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let gutter = cx.palette().navigation_palette().sidebar;
        let main_panel = || resizable_panel().bg(gutter).pt(px(8.));
        let collapsed_panel = |body: AnyElement| {
            div().size_full().bg(gutter).pt(px(8.)).pl(px(4.)).child(body).into_any_element()
        };
        let on_sidebar_resize = cx.listener(|this, state: &Entity<ResizableState>, _window, cx| {
            if let Some(w) = state.read(cx).sizes().first() {
                let next = f32::from(*w);
                if (this.sidebar_width - next).abs() > 0.5 {
                    this.sidebar_width = next;
                    this.schedule_pane_size_save(cx);
                }
            }
        });
        // Keep the resize hit areas and cursors, with no painted pane dividers.
        let handles: gpui_kit::base::ResizeHandleRenderer = std::rc::Rc::new(|_, _, _| Some(Empty.into_any_element()));
        let collapsed = self.is_sidebar_collapsed();
        if matches!(self.module, Module::Contacts | Module::Calendar) {
            self.browser_bodies.borrow_mut().clear();
            self.prepared_docs.borrow_mut().clear();
            self.preparing_docs.borrow_mut().clear();
        }
        if self.module == Module::Contacts {
            let contacts = rounded_pane(self.render_contacts_main(cx), gutter, px(0.)).into_any_element();
            if collapsed {
                return collapsed_panel(contacts);
            }
            return h_resizable("main-contacts")
                .with_state(&self.panes)
                .with_handle_appearance(handles)
                .child(resizable_panel().size(px(self.sidebar_width)).size_range(px(180.)..px(360.)).child(self.render_contacts_sidebar(cx).into_any_element()))
                .child(main_panel().child(contacts))
                .on_resize(on_sidebar_resize)
                .into_any_element();
        }
        if self.module == Module::Calendar {
            let calendar = rounded_pane(self.render_calendar_main(cx), gutter, px(0.)).into_any_element();
            if collapsed {
                return collapsed_panel(calendar);
            }
            return h_resizable("main-calendar")
                .with_state(&self.panes)
                .with_handle_appearance(handles)
                .child(resizable_panel().size(px(self.sidebar_width)).size_range(px(180.)..px(360.)).child(self.render_calendar_sidebar(cx).into_any_element()))
                .child(main_panel().child(calendar))
                .on_resize(on_sidebar_resize)
                .into_any_element();
        }
        let list = rounded_pane(self.render_list(cx), gutter, px(8.)).into_any_element();
        let reader = rounded_pane(self.render_reader(cx), gutter, px(0.)).into_any_element();

        let content = match self.reading_pane {
            ReadingPane::Right => h_resizable("content-h")
                .with_state(&self.content_panes_h)
                .with_handle_appearance(handles.clone())
                .child(resizable_panel().size(px(self.list_width)).size_range(px(260.)..px(640.)).child(list))
                .child(resizable_panel().bg(gutter).pl(px(5.)).child(reader))
                .on_resize(cx.listener(|this, state: &Entity<ResizableState>, _window, cx| {
                    if let Some(w) = state.read(cx).sizes().first() {
                        let next = f32::from(*w);
                        if (this.list_width - next).abs() > 0.5 {
                            this.list_width = next;
                            this.schedule_pane_size_save(cx);
                        }
                    }
                })),
            ReadingPane::Bottom => v_resizable("content-v")
                .with_state(&self.content_panes_v)
                .with_handle_appearance(handles.clone())
                .child(resizable_panel().size(px(self.list_height)).size_range(px(160.)..px(900.)).child(list))
                .child(resizable_panel().bg(gutter).pt(px(8.)).child(reader))
                .on_resize(cx.listener(|this, state: &Entity<ResizableState>, _window, cx| {
                    if let Some(h) = state.read(cx).sizes().first() {
                        let next = f32::from(*h);
                        if (this.list_height - next).abs() > 0.5 {
                            this.list_height = next;
                            this.schedule_pane_size_save(cx);
                        }
                    }
                })),
        };

        if collapsed {
            return collapsed_panel(content.into_any_element());
        }

        let sidebar = self.render_sidebar(cx).into_any_element();
        h_resizable("main")
            .with_state(&self.panes)
            .with_handle_appearance(handles)
            .child(resizable_panel().size(px(self.sidebar_width)).size_range(px(180.)..px(360.)).child(sidebar))
            .child(main_panel().child(content))
            .on_resize(on_sidebar_resize)
            .into_any_element()
    }
}

fn apply_local_writes(store: &Store, writes: Vec<(AccountId, LocalWrite)>) -> Vec<String> {
    writes
        .into_iter()
        .filter_map(|(acct, w)| {
            match w {
                LocalWrite::Change(c) => store.apply_change(&acct, c).map(|_| ()),
                LocalWrite::MoveFocus { ids, focused, sender } => {
                    store.set_focus_override_and_rule(&acct, &ids, Some(focused), sender.as_deref())
                }
                LocalWrite::Snooze { conversation_id, wake_at } => {
                    store.snooze_conversation(&acct, &conversation_id, wake_at).map(|_| ())
                }
                LocalWrite::CancelSnooze { conversation_id } => {
                    store.cancel_snooze(&acct, &conversation_id).map(|_| ())
                }
            }
            .err()
            .map(|e| e.to_string())
        })
        .collect()
}

/// Expands a leading `~` to the home directory.
fn shellexpand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return format!("{}/{rest}", home.to_string_lossy());
        }
    }
    path.to_owned()
}

/// A path in `dir` for a file called `name` that neither exists yet nor was handed out in
/// `taken`: `name`, then `name (2)`, `name (3)`…, keeping the extension last. Slashes in a
/// sender's file name can't reach another folder.
fn free_file_name(dir: &std::path::Path, name: &str, taken: &mut HashSet<PathBuf>) -> PathBuf {
    let safe: String = name.chars().map(|c| if matches!(c, '/' | '\\' | '\0') { '_' } else { c }).collect();
    let safe = if safe.trim().is_empty() || safe.starts_with('.') { format!("attachment{safe}") } else { safe };
    let (stem, ext) = match safe.rfind('.') {
        Some(i) if i > 0 => (safe[..i].to_owned(), safe[i..].to_owned()),
        _ => (safe.clone(), String::new()),
    };
    let mut n = 1;
    loop {
        let candidate = dir.join(if n == 1 { safe.clone() } else { format!("{stem} ({n}){ext}") });
        if !candidate.exists() && taken.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// The app icon drawn from vectors: midnight rounded tile, ivory horizon mark, amber beacon.
/// Crisp at any scale, unlike a downscaled bitmap.
/// The mark and wordmark at the left of the title bar.
fn brand_tile(size: f32) -> impl IntoElement {
    let midnight: Hsla = Rgba::from(gpui_kit::rgb(0x101C24)).into();
    let ivory: Hsla = Rgba::from(gpui_kit::rgb(0xF0EBDD)).into();
    let amber: Hsla = Rgba::from(gpui_kit::rgb(0xFF9D32)).into();
    // Geometry from branding/assets/overlook-app-icon.svg (128-unit canvas): the mark is
    // inset 10 units and scaled .84375; the beacon sits at (79, 42) with radius 5.
    let inset = size * 10. / 128.;
    let mark = size * 108. / 128.;
    let dot = size * 10. * 0.84375 / 128.;
    let dot_cx = inset + mark * 79. / 128.;
    let dot_cy = inset + mark * 42. / 128.;
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .rounded(px(size * 28. / 128.))
        .bg(midnight)
        .child(svg().path("overlook/symbolic.svg").absolute().left(px(inset)).top(px(inset)).size(px(mark)).text_color(ivory))
        .child(div().absolute().left(px(dot_cx - dot / 2.)).top(px(dot_cy - dot / 2.)).size(px(dot)).rounded_full().bg(amber))
}

impl Focusable for MailWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MailWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.composer_owner.is_some() { return self.render_composer_window(cx).into_any_element(); }
        if self.message_owner.is_some() { return self.render_message_window(window, cx).into_any_element(); }
        crate::watchdog::mark("render");
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::info!("startup: first frame after {} ms", crate::since_start_ms());
        }
        // Adding an account ends on the page the moment a new one is connected.
        if self.adding_account.as_ref().is_some_and(|before| self.accounts.iter().any(|a| !before.contains(&a.id))) {
            self.adding_account = None;
        }
        if !self.has_account() || self.adding_account.is_some() {
            return self.render_no_account(window, cx).into_any_element();
        }
        let p: Palette = *cx.palette();
        let macos = cfg!(target_os = "macos");
        let no_modal = self.settings.is_none()
            && self.account_setup.is_none()
            && self.palette.is_none()
            && self.folder_prompt.is_none();
        let menu_can_act = no_modal && self.composer.is_none();
        let message_selected = no_modal
            && self.module == Module::Mail
            && (self.composer.is_none() || self.composer_is_inline())
            && self.outbox_selected.is_none()
            && (self.multi_selected() || !self.thread.is_empty());
        let root = v_flex()
            .id("mail-window")
            .key_context(WINDOW_CONTEXT)
            .track_focus(&self.focus_handle);
        #[cfg(target_os = "macos")]
        let root = self.native_mail_menu_actions(
            self.native_window_menu_actions(root, cx),
            menu_can_act,
            message_selected,
            window,
            cx,
        );
        root.on_action(cx.listener(Self::on_compose))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_command_palette))
            .on_action(cx.listener(Self::on_format_bold))
            .on_action(cx.listener(Self::on_format_italic))
            .on_action(cx.listener(Self::on_format_strike))
            .on_action(cx.listener(Self::on_format_code))
            .on_action(cx.listener(Self::on_format_bullets))
            .on_action(cx.listener(Self::on_format_numbers))
            .on_action(cx.listener(Self::on_format_quote))
            .on_action(cx.listener(Self::on_toggle_preview))
            .on_action(cx.listener(Self::on_escape))
            .on_action(cx.listener(Self::on_send))
            .on_action(cx.listener(Self::on_toggle_message_history))
            .on_action(cx.listener(Self::on_pop_out_composer))
            .on_action(cx.listener(Self::on_reply))
            .when(!macos || (message_selected && !self.multi_selected()), |root| {
                root.on_action(cx.listener(Self::on_reply_all))
                    .on_action(cx.listener(Self::on_forward))
            })
            .on_action(cx.listener(Self::on_next))
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_archive))
            .when(!macos || (message_selected && !self.removal_state().0), |root| {
                root.on_action(cx.listener(Self::on_trash))
            })
            .when(!macos || message_selected, |root| {
                root.on_action(cx.listener(Self::on_toggle_star))
                    .on_action(cx.listener(Self::on_toggle_read))
                    .on_action(cx.listener(Self::on_move_selected))
            })
            .on_action(cx.listener(Self::on_extend_next))
            .on_action(cx.listener(Self::on_extend_prev))
            .on_action(cx.listener(Self::on_select_all))
            .on_action(cx.listener(Self::on_delete_forever))
            .on_action(cx.listener(Self::on_open_selected))
            .on_action(cx.listener(Self::on_sync_now))
            .on_action(cx.listener(Self::on_rename_folder))
            .on_action(cx.listener(Self::on_switch_mail))
            .on_action(cx.listener(Self::on_switch_calendar))
            .on_action(cx.listener(Self::on_switch_contacts))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_cal_prev))
            .on_action(cx.listener(Self::on_cal_next))
            .on_action(cx.listener(Self::on_cal_today))
            .on_action(cx.listener(Self::on_cal_day))
            .on_action(cx.listener(Self::on_cal_week))
            .on_action(cx.listener(Self::on_cal_agenda))
            .on_action(cx.listener(Self::on_cal_month))
            .on_action(cx.listener(Self::on_cal_delete_selected))
            .on_action(cx.listener(Self::on_cal_edit_selected))
            .when(!macos || (menu_can_act && self.new_event.is_none()), |root| {
                root.on_action(cx.listener(Self::on_new_event))
            })
            .on_action(cx.listener(Self::on_cal_select_next))
            .on_action(cx.listener(Self::on_cal_select_previous))
            .on_action(cx.listener(Self::on_save_calendar_event))
            .on_action(cx.listener(Self::on_open_settings))
            // Deferred: Quit asks each composer (perhaps this one) to save its draft first.
            .on_action(cx.listener(|_, _: &QuitOverlook, _window, cx| cx.defer(crate::lifecycle::quit)))
            .on_action(cx.listener(|this, _: &UndoLast, window, cx| this.undo_last(window, cx)))
            .on_action(cx.listener(|this, _: &ShowHistory, window, cx| this.open_history(window, cx)))
            .on_action(cx.listener(Self::on_snooze_selected))
            .on_action(cx.listener(Self::on_unsnooze_selected))
            .size_full()
            .bg(p.background)
            .text_color(p.foreground)
            .font_family(SharedString::from(self.prefs.fonts.effective_ui_family().to_owned()))
            .text_size(ui_px(13.))
            .relative()
            .child(
                v_flex().size_full().min_h_0()
                    // Span the native buttons on macOS. The brand leads the toolbar below.
                    .when(macos, |shell| shell.child(self.render_header(cx)))
                    .child(h_flex().flex_1().w_full().min_h_0()
                        .child(self.render_app_rail(cx))
                        .child(v_flex().flex_1().min_w_0().h_full()
                            .when(!macos, |pane| pane.child(self.render_header(cx)))
                            .child(self.render_app_toolbar(window.viewport_size().width - px(shell::RAIL_WIDTH), window, cx))
                            .children(self.render_update_banner(cx))
                            .children(self.render_banner(cx))
                            .children(self.render_time_zone_prompt(cx))
                            .child(div().flex_1().min_h_0().child(self.render_body(cx)))
                            .child(self.render_status_bar(cx)))),
            )
            .when(self.settings.is_some(), |d| d.child(self.render_settings(cx)))
            .when(self.cal_subscription_modal.is_some(), |d| d.child(self.render_subscription_modal(cx)))
            .when(self.account_setup.is_some(), |d| d.child(self.render_account_setup(cx)))
            .when(self.module == Module::Calendar && self.new_event.as_ref().is_some_and(|f| f.dragged.is_some()), |d| d.child(self.render_event_modal(cx)))
            .when(self.event_in_modal().is_some(), |d| d.child(self.render_event_details_modal(cx)))
            .when(self.folder_prompt.is_some(), |d| d.child(self.render_folder_prompt(cx)))
            .when(self.snooze_modal.is_some(), |d| d.child(self.render_snooze_modal(cx)))
            .when(self.history.is_some(), |d| d.child(self.render_history(cx)))
            .when(self.quick_look.is_some(), |d| d.child(self.render_quick_look(cx)))
            .when(self.palette.is_some(), |d| d.child(self.render_palette(cx)))
            .into_any_element()
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::sign_in_mismatch;

    #[test]
    fn signing_in_as_another_google_account_is_called_out() {
        assert_eq!(sign_in_mismatch(None, "b@example.com", true), None);
        assert_eq!(sign_in_mismatch(Some("A@Example.com"), "a@example.com", false), None);
        let added = sign_in_mismatch(Some("a@example.com"), "b@example.com", true).unwrap();
        assert!(added.contains("b@example.com was added") && added.contains("a@example.com still needs"), "{added}");
        let existing = sign_in_mismatch(Some("a@example.com"), "b@example.com", false).unwrap();
        assert!(!existing.contains("added") && existing.contains("not a@example.com"), "{existing}");
    }
}

#[cfg(test)]
mod new_mail_tests {
    use super::new_inbox_mail;
    use overlook_core::prefs::NewMailNotifications;
    use overlook_core::*;
    use overlook_store::Store;

    #[test]
    fn only_mail_that_arrived_since_the_last_index_is_announced() {
        let store = Store::open_in_memory().unwrap();
        let account = crate::seed_sample_account(&store).unwrap();
        let before = store.mail_index(&account.id).unwrap();
        let inbox = before.labels().iter().find(|l| l.kind == LabelKind::Inbox).unwrap().id.clone();
        let mut fresh = before
            .message(&before.message_ids_in(&before.conversations(&account.email, &overlook_store::MailboxView::Kind(LabelKind::Inbox), overlook_store::ListFilter::All, None)[0].id)[0])
            .unwrap()
            .clone();
        fresh.id = MessageId::from("brand-new");
        fresh.conversation_id = ConversationId::from("brand-new-conv");
        fresh.provider_id = Some(ProviderId("brand-new".into()));
        fresh.attachments.clear();
        fresh.is_read = false;
        fresh.is_outgoing = false;
        fresh.date = 5_000_000_000_000;
        fresh.label_ids = [inbox].into_iter().collect();
        fresh.body = Body { text: Some("Hi".into()), html: None };
        store.upsert_messages(&[fresh]).unwrap();
        let after = store.mail_index(&account.id).unwrap();

        let found = new_inbox_mail(&before, &after, &account.email, NewMailNotifications::All, false, 0);
        assert_eq!(found.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["brand-new"]);
        assert!(new_inbox_mail(&before, &after, &account.email, NewMailNotifications::Off, false, 0).is_empty());
        assert!(new_inbox_mail(&after, &after, &account.email, NewMailNotifications::All, false, 0).is_empty(), "nothing new");
        assert!(new_inbox_mail(&before, &after, &account.email, NewMailNotifications::All, false, 6_000_000_000_000).is_empty(), "older than the session");
    }
}

#[cfg(test)]
mod save_all_tests {
    use super::free_file_name;
    use std::collections::HashSet;
    // The parent's GPUI glob also exports a `test` proc macro.
    use std::prelude::v1::test;

    #[test]
    fn files_saved_together_never_replace_each_other_or_leave_the_folder() {
        let dir = std::env::temp_dir().join(format!("overlook-save-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Brief.pdf"), b"already here").unwrap();
        let mut taken = HashSet::new();
        assert_eq!(free_file_name(&dir, "Brief.pdf", &mut taken), dir.join("Brief (2).pdf"));
        assert_eq!(free_file_name(&dir, "Brief.pdf", &mut taken), dir.join("Brief (3).pdf"));
        assert_eq!(free_file_name(&dir, "notes", &mut taken), dir.join("notes"));
        assert_eq!(free_file_name(&dir, "../../etc/passwd", &mut taken), dir.join("attachment.._.._etc_passwd"));
        assert_eq!(free_file_name(&dir, "", &mut taken), dir.join("attachment"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod blocking_io_tests {
    use super::{block_on_thread, spawn_blocking_async};
    // The parent's GPUI glob also exports a `test` proc macro.
    use std::prelude::v1::test;

    #[test]
    fn spawn_blocking_async_allows_nested_tokio_block_on_and_async_wakeups() {
        let out = block_on_thread(spawn_blocking_async(async {
            // Confirm an async wakeup across threads completes cleanly.
            let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
            std::thread::spawn(move || {
                let _ = tx.send(21);
            });
            let first = rx.await.unwrap();
            // Confirm calling a separate Tokio Runtime::block_on inside the future does not panic.
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let second = rt.block_on(async { 21u32 });
            first + second
        }));
        assert_eq!(out, Some(42));
    }
}

#[cfg(test)]
mod multi_account_tests {
    use super::{apply_local_writes, combine_inbox_conversations, format_account_menu_label, ConversationRef, LocalWrite};
    use overlook_core::*;
    use overlook_store::{ListFilter, LocalChange, MailboxView, Store};
    use std::collections::BTreeSet;
    // The parent's GPUI glob also exports a `test` proc macro.
    use std::prelude::v1::test;

    fn google_account(id: &str, name: &str, email: &str) -> Account {
        Account {
            id: AccountId::from(id),
            provider: ProviderKind::Gmail,
            display_name: name.into(),
            email: email.into(),
            created_at: 1_000,
        }
    }

    fn seed_google_inbox(store: &Store, account: &Account) -> (LabelId, LabelId) {
        store.upsert_account(account).unwrap();
        let inbox = LabelId::from(format!("{}:INBOX", account.id.0));
        let trash = LabelId::from(format!("{}:TRASH", account.id.0));
        for label in [
            Label {
                id: inbox.clone(),
                account_id: account.id.clone(),
                kind: LabelKind::Inbox,
                name: "Inbox".into(),
                provider_id: Some(ProviderId("INBOX".into())),
                color: None,
                sort_order: 0,
            },
            Label {
                id: trash.clone(),
                account_id: account.id.clone(),
                kind: LabelKind::Trash,
                name: "Trash".into(),
                provider_id: Some(ProviderId("TRASH".into())),
                color: None,
                sort_order: 1,
            },
        ] {
            store.upsert_label(&label).unwrap();
        }
        (inbox, trash)
    }

    fn msg(account: &Account, id: &str, conv: &str, subject: &str, date: i64, inbox: &LabelId) -> Message {
        Message {
            id: MessageId::from(id),
            account_id: account.id.clone(),
            conversation_id: ConversationId::from(conv),
            provider_id: Some(ProviderId(id.into())),
            from: Address::named("Sender", "sender@example.com"),
            to: vec![Address::named(&account.display_name, &account.email)],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            subject: subject.into(),
            snippet: format!("Snippet for {subject}"),
            body: Body { text: Some("Hello".into()), html: None },
            date,
            is_read: false,
            is_starred: false,
            is_outgoing: false,
            label_ids: [inbox.clone()].into_iter().collect::<BTreeSet<_>>(),
            attachments: Vec::new(),
            rfc_message_id: Some(format!("<{id}@example.com>")),
            in_reply_to: None,
            references: Vec::new(),
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        }
    }

    #[test]
    fn account_menu_label_shows_name_and_address() {
        assert_eq!(
            format_account_menu_label(None, "Work Jason", "jason@work.example", "Gmail"),
            "Work Jason · jason@work.example"
        );
        assert_eq!(
            format_account_menu_label(Some("Personal"), "Jason", "jason@gmail.com", "Gmail"),
            "Personal · jason@gmail.com"
        );
        assert_eq!(
            format_account_menu_label(None, "jason@gmail.com", "jason@gmail.com", "Gmail"),
            "jason@gmail.com · Gmail"
        );
    }

    #[test]
    fn active_account_setting_switches_both_ways_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("overlook.db");
        let a = google_account("gmail:one@gmail.com", "One", "one@gmail.com");
        let b = google_account("gmail:two@gmail.com", "Two", "two@gmail.com");
        {
            let store = Store::open(&db).unwrap();
            store.upsert_account(&a).unwrap();
            store.upsert_account(&b).unwrap();
            store.set_setting("active_account", &b.id).unwrap();
        }
        {
            let store = Store::open(&db).unwrap();
            assert_eq!(store.setting::<AccountId>("active_account").unwrap(), Some(b.id.clone()));
            store.set_setting("active_account", &a.id).unwrap();
        }
        {
            let store = Store::open(&db).unwrap();
            assert_eq!(store.setting::<AccountId>("active_account").unwrap(), Some(a.id.clone()));
        }
    }

    #[test]
    fn all_inboxes_merges_newest_first_and_keeps_identical_threads_separate_per_account() {
        let store = Store::open_in_memory().unwrap();
        let a = google_account("gmail:one@gmail.com", "One", "one@gmail.com");
        let b = google_account("gmail:two@gmail.com", "Two", "two@gmail.com");
        let (inbox_a, _) = seed_google_inbox(&store, &a);
        let (inbox_b, _) = seed_google_inbox(&store, &b);

        // Similar mail sent to both accounts, even sharing a raw ConversationId, must remain distinct per account.
        store
            .upsert_messages(&[
                msg(&a, "a-old", "shared-thread", "Newsletter", 1_000, &inbox_a),
                msg(&b, "b-mid", "shared-thread", "Newsletter", 2_000, &inbox_b),
                msg(&a, "a-new", "a-only", "Urgent", 3_000, &inbox_a),
            ])
            .unwrap();

        let idx_a = store.mail_index(&a.id).unwrap();
        let idx_b = store.mail_index(&b.id).unwrap();
        let inbox = MailboxView::Kind(LabelKind::Inbox);
        let combined = combine_inbox_conversations([
            idx_a.conversations(&a.email, &inbox, ListFilter::All, None),
            idx_b.conversations(&b.email, &inbox, ListFilter::All, None),
        ]);

        assert_eq!(combined.len(), 3);
        assert_eq!(combined[0].account_id, a.id);
        assert_eq!(combined[0].latest, 3_000);
        assert_eq!(combined[1].account_id, b.id);
        assert_eq!(combined[1].latest, 2_000);
        assert_eq!(combined[2].account_id, a.id);
        assert_eq!(combined[2].latest, 1_000);
        assert_ne!(ConversationRef::of(&combined[1]), ConversationRef::of(&combined[2]));
    }

    #[test]
    fn cross_account_archive_and_trash_act_on_each_owning_account() {
        let store = Store::open_in_memory().unwrap();
        let a = google_account("gmail:one@gmail.com", "One", "one@gmail.com");
        let b = google_account("gmail:two@gmail.com", "Two", "two@gmail.com");
        let (inbox_a, _) = seed_google_inbox(&store, &a);
        let (inbox_b, trash_b) = seed_google_inbox(&store, &b);

        let m_a = msg(&a, "m-a1", "a:t1", "Alpha", 1_000, &inbox_a);
        let m_b = msg(&b, "m-b1", "b:t1", "Beta", 2_000, &inbox_b);
        store.upsert_messages(&[m_a.clone(), m_b.clone()]).unwrap();

        let errors = apply_local_writes(
            &store,
            vec![
                (a.id.clone(), LocalWrite::Change(LocalChange::Archive { message_ids: vec![m_a.id.clone()] })),
                (b.id.clone(), LocalWrite::Change(LocalChange::Trash { message_ids: vec![m_b.id.clone()] })),
            ],
        );
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        let updated_a = store.message(&m_a.id).unwrap().unwrap();
        let updated_b = store.message(&m_b.id).unwrap().unwrap();
        assert!(!updated_a.has_label(&inbox_a), "account A message should be archived");
        assert!(!updated_b.has_label(&inbox_b), "account B message should leave Inbox");
        assert!(updated_b.has_label(&trash_b), "account B message should be in account B Trash");
        assert_eq!(store.pending_operations(&a.id).unwrap().len(), 1);
        assert_eq!(store.pending_operations(&b.id).unwrap().len(), 1);
    }

    #[test]
    fn reply_draft_uses_thread_owning_account() {
        let a = google_account("gmail:one@gmail.com", "One", "one@gmail.com");
        let b = google_account("gmail:two@gmail.com", "Two", "two@gmail.com");
        let inbox_b = LabelId::from("gmail:two@gmail.com:INBOX");
        let source = msg(&b, "m-b1", "b:t1", "Hello from B", 2_000, &inbox_b);
        let owner_b = Address::named(&b.display_name, &b.email);
        let draft = Draft::in_response_to_with(b.id.clone(), DraftKind::Reply, &source, &owner_b, 3_000, true);
        assert_eq!(draft.account_id, b.id);
        assert_ne!(draft.account_id, a.id);
        assert_eq!(draft.in_reply_to, Some(source.id));
    }
}

#[cfg(test)]
mod sidebar_collapse_tests {
    use super::{Module, SidebarCollapsed};
    use gpui_kit::AssetSource;

    #[test]
    fn collapsed_state_toggles_and_persists_per_module() {
        let mut state = SidebarCollapsed::default();
        assert!(!state.is_collapsed(Module::Mail));
        assert!(!state.is_collapsed(Module::Calendar));
        assert!(!state.is_collapsed(Module::Contacts));

        assert!(state.toggle(Module::Contacts));
        assert!(!state.is_collapsed(Module::Mail));
        assert!(!state.is_collapsed(Module::Calendar));
        assert!(state.is_collapsed(Module::Contacts));

        assert!(state.toggle(Module::Mail));
        assert!(state.is_collapsed(Module::Mail));
        assert!(!state.is_collapsed(Module::Calendar));

        let json = serde_json::to_string(&state).unwrap();
        let decoded: SidebarCollapsed = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, state);

        // Partial legacy JSON fills missing modules with `false`.
        let partial: SidebarCollapsed = serde_json::from_str(r#"{"calendar":true}"#).unwrap();
        assert!(!partial.mail);
        assert!(partial.calendar);
        assert!(!partial.contacts);
    }

    #[test]
    fn sidebar_toggle_icons_are_bundled() {
        assert!(crate::assets::Assets.load("icons/panel-left-open.svg").unwrap().is_some());
        assert!(crate::assets::Assets.load("icons/panel-left-close.svg").unwrap().is_some());
    }
}
