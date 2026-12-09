//! Device-local email snooze storage and wakeup logic.

use crate::{apply_queued_change_tx, load_messages_with, LocalChange, Result, Store, StoreError};
use overlook_core::snooze::{build_snooze_baseline, is_new_inbound_reply};
use overlook_core::time::{now, Timestamp};
use overlook_core::*;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::{BTreeSet, HashMap, HashSet};

fn row_to_snooze(r: &Row<'_>) -> rusqlite::Result<ConversationSnooze> {
    let msg_ids_json: String = r.get(5)?;
    let rfc_ids_json: String = r.get(6)?;
    let baseline_message_ids: BTreeSet<MessageId> = serde_json::from_str(&msg_ids_json).unwrap_or_default();
    let baseline_rfc_ids: BTreeSet<String> = serde_json::from_str(&rfc_ids_json).unwrap_or_default();
    Ok(ConversationSnooze {
        account_id: AccountId(r.get(0)?),
        conversation_id: ConversationId(r.get(1)?),
        wake_at: r.get(2)?,
        snoozed_at: r.get(3)?,
        baseline_latest_inbound: r.get(4)?,
        baseline_message_ids,
        baseline_rfc_ids,
    })
}

fn label_id_of_kind_tx(tx: &Connection, account: &AccountId, kind: LabelKind) -> Result<Option<LabelId>> {
    Ok(tx
        .prepare_cached("SELECT id FROM labels WHERE account_id=?1 AND kind=?2 LIMIT 1")?
        .query_row(params![account.0, kind.as_key()], |r| Ok(LabelId(r.get(0)?)))
        .optional()?)
}

fn load_snooze_tx(tx: &Connection, account: &AccountId, conversation: &ConversationId) -> Result<Option<ConversationSnooze>> {
    Ok(tx
        .prepare_cached(
            "SELECT account_id, conversation_id, wake_at, snoozed_at, baseline_latest_inbound,
                    baseline_message_ids_json, baseline_rfc_ids_json
             FROM conversation_snoozes
             WHERE account_id=?1 AND conversation_id=?2",
        )?
        .query_row(params![account.0, conversation.0], row_to_snooze)
        .optional()?)
}

pub(crate) fn has_any_snoozes_tx(tx: &Connection) -> Result<bool> {
    let found: Option<i64> = tx
        .prepare_cached("SELECT 1 FROM conversation_snoozes LIMIT 1")?
        .query_row([], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn snoozes_map_tx(tx: &Connection, account: &AccountId) -> Result<HashMap<ConversationId, Timestamp>> {
    let mut stmt = tx.prepare_cached(
        "SELECT conversation_id, wake_at FROM conversation_snoozes WHERE account_id=?1",
    )?;
    let rows = stmt.query_map([&account.0], |r| Ok((ConversationId(r.get(0)?), r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<HashMap<_, _>, _>>()?)
}

/// Wakes any active snooze whose conversation received a genuinely new inbound reply in `messages`.
pub(crate) fn wake_snoozes_for_incoming_tx(
    tx: &Connection,
    messages: &[Message],
) -> Result<Vec<(AccountId, ConversationId)>> {
    if messages.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(Vec::new());
    }
    let mut grouped: HashMap<(&AccountId, &ConversationId), Vec<&Message>> = HashMap::new();
    for m in messages {
        if m.conversation_id.0.is_empty() {
            continue;
        }
        grouped.entry((&m.account_id, &m.conversation_id)).or_default().push(m);
    }

    let mut label_cache: HashMap<AccountId, (Option<LabelId>, Option<LabelId>)> = HashMap::new();
    let mut woken = Vec::new();
    for ((account_id, conversation_id), msgs) in grouped {
        let Some(snooze) = load_snooze_tx(tx, account_id, conversation_id)? else {
            continue;
        };
        let (trash_id, spam_id) = match label_cache.get(account_id) {
            Some(pair) => pair.clone(),
            None => {
                let pair = (
                    label_id_of_kind_tx(tx, account_id, LabelKind::Trash)?,
                    label_id_of_kind_tx(tx, account_id, LabelKind::Spam)?,
                );
                label_cache.insert(account_id.clone(), pair.clone());
                pair
            }
        };
        let triggered = msgs
            .iter()
            .any(|m| is_new_inbound_reply(&snooze, m, trash_id.as_ref(), spam_id.as_ref()));
        if triggered {
            tx.prepare_cached(
                "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
            )?
            .execute(params![account_id.0, conversation_id.0])?;
            return_to_inbox_tx(tx, account_id, conversation_id, now())?;
            woken.push((account_id.clone(), conversation_id.clone()));
        }
    }
    Ok(woken)
}

/// Resolves distinct conversation IDs belonging to `message_ids` under `account`.
pub(crate) fn conversation_ids_for_messages_tx(
    tx: &Connection,
    account: &AccountId,
    message_ids: &[MessageId],
) -> Result<Vec<ConversationId>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stmt = tx.prepare_cached("SELECT conversation_id FROM messages WHERE account_id=?1 AND id=?2")?;
    for id in message_ids {
        if let Some(conv) = stmt
            .query_row(params![account.0, id.0], |r| Ok(ConversationId(r.get(0)?)))
            .optional()?
        {
            if seen.insert(conv.clone()) {
                out.push(conv);
            }
        }
    }
    Ok(out)
}

/// Clears active snoozes for conversations touched by `message_ids` (used on archive, trash,
/// spam, or permanent delete so snoozed rows don't linger in Snoozed).
pub(crate) fn clear_snoozes_for_messages_tx(
    tx: &Connection,
    account: &AccountId,
    message_ids: &[MessageId],
) -> Result<usize> {
    if message_ids.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(0);
    }
    let convs = conversation_ids_for_messages_tx(tx, account, message_ids)?;
    let mut del = tx.prepare_cached(
        "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
    )?;
    let mut removed = 0;
    for conv in convs {
        removed += del.execute(params![account.0, conv.0])?;
    }
    Ok(removed)
}

fn has_active_inbox_tx(
    tx: &Connection,
    account: &AccountId,
    conversation: &ConversationId,
    inbox: &LabelId,
) -> Result<bool> {
    let found: Option<i64> = tx
        .prepare_cached(
            "SELECT 1 FROM messages m
             JOIN message_labels ml ON ml.message_id = m.id
             WHERE m.account_id=?1 AND m.conversation_id=?2 AND ml.label_id=?3
               AND NOT EXISTS (
                   SELECT 1 FROM message_labels ml2
                   JOIN labels l2 ON l2.id = ml2.label_id
                   WHERE ml2.message_id = m.id AND l2.kind IN ('trash', 'spam', 'archive')
               )
             LIMIT 1",
        )?
        .query_row(params![account.0, conversation.0, inbox.0], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

fn has_non_trash_spam_message_tx(
    tx: &Connection,
    account: &AccountId,
    conversation: &ConversationId,
) -> Result<bool> {
    let found: Option<i64> = tx
        .prepare_cached(
            "SELECT 1 FROM messages m
             WHERE m.account_id=?1 AND m.conversation_id=?2
               AND NOT EXISTS (
                   SELECT 1 FROM message_labels ml2
                   JOIN labels l2 ON l2.id = ml2.label_id
                   WHERE ml2.message_id = m.id AND l2.kind IN ('trash', 'spam')
               )
             LIMIT 1",
        )?
        .query_row(params![account.0, conversation.0], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

/// Captures active snoozed conversations that currently have a message in Inbox (excluding
/// Trash, Spam, or Archive) before a sync/delete mutation runs.
pub(crate) fn snapshot_snoozed_inbox_tx(
    tx: &Connection,
) -> Result<HashSet<(AccountId, ConversationId)>> {
    let mut stmt = tx.prepare_cached(
        "SELECT DISTINCT cs.account_id, cs.conversation_id
         FROM conversation_snoozes cs
         JOIN messages m ON m.account_id = cs.account_id AND m.conversation_id = cs.conversation_id
         JOIN message_labels ml ON ml.message_id = m.id
         JOIN labels l ON l.id = ml.label_id AND l.account_id = cs.account_id
         WHERE l.kind = 'inbox'
           AND NOT EXISTS (
               SELECT 1 FROM message_labels ml2
               JOIN labels l2 ON l2.id = ml2.label_id
               WHERE ml2.message_id = m.id AND l2.kind IN ('trash', 'spam', 'archive')
           )",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((AccountId(r.get(0)?), ConversationId(r.get(1)?)))
    })?;
    Ok(rows.collect::<std::result::Result<HashSet<_>, _>>()?)
}

/// Clears active snoozes for conversations in `convs` that no longer have any message
/// in Inbox (excluding messages in Trash, Spam, or Archive).
pub(crate) fn clear_snoozes_without_inbox_tx(
    tx: &Connection,
    account: &AccountId,
    convs: &[ConversationId],
) -> Result<usize> {
    if convs.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(0);
    }
    let Some(inbox) = label_id_of_kind_tx(tx, account, LabelKind::Inbox)? else {
        return Ok(0);
    };
    let mut del = tx.prepare_cached(
        "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
    )?;
    let mut removed = 0;
    for conv in convs {
        if !has_active_inbox_tx(tx, account, conv, &inbox)? {
            removed += del.execute(params![account.0, conv.0])?;
        }
    }
    Ok(removed)
}

/// Puts a conversation whose snooze ended back in the Inbox when none of its messages is
/// there (it was snoozed from Archive, Sent or a folder): its latest message outside Trash
/// and Spam gets the Inbox label, as a queued change so the server follows.
fn return_to_inbox_tx(tx: &Connection, account: &AccountId, conversation: &ConversationId, ts: Timestamp) -> Result<()> {
    let Some(inbox) = label_id_of_kind_tx(tx, account, LabelKind::Inbox)? else {
        return Ok(());
    };
    let trash = label_id_of_kind_tx(tx, account, LabelKind::Trash)?;
    let spam = label_id_of_kind_tx(tx, account, LabelKind::Spam)?;
    let msgs = load_messages_with(
        tx,
        "WHERE m.account_id=?1 AND m.conversation_id=?2",
        params![account.0, conversation.0],
        false,
    )?;
    let in_trash_or_spam = |m: &Message| [&trash, &spam].into_iter().flatten().any(|l| m.has_label(l));
    if msgs.iter().any(|m| m.has_label(&inbox) && !in_trash_or_spam(m)) {
        return Ok(());
    }
    let latest = msgs
        .iter()
        .filter(|m| !in_trash_or_spam(m))
        .max_by_key(|m| m.date);
    if let Some(latest) = latest {
        apply_queued_change_tx(tx, account, LocalChange::AddLabel { message_ids: vec![latest.id.clone()], label_id: inbox }, ts)?;
    }
    Ok(())
}

/// Evicts stale snoozes for conversations in `convs`:
/// - If a snoozed conversation previously had an active Inbox message (`had_inbox_before`),
///   evict its snooze if remote sync or label removal moved it out of Inbox or into Archive/Trash/Spam.
/// - If it was snoozed from Archive, Sent, or a folder (not in `had_inbox_before`), preserve
///   the snooze across routine sync refreshes and evict only if no non-Trash/non-Spam message remains.
pub(crate) fn evict_stale_snoozes_for_conversations_tx(
    tx: &Connection,
    account: &AccountId,
    convs: &[ConversationId],
    had_inbox_before: &HashSet<(AccountId, ConversationId)>,
) -> Result<usize> {
    if convs.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(0);
    }
    let snoozed = snoozes_map_tx(tx, account)?;
    if snoozed.is_empty() {
        return Ok(0);
    }
    let inbox = label_id_of_kind_tx(tx, account, LabelKind::Inbox)?;
    let mut del = tx.prepare_cached(
        "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
    )?;
    let mut removed = 0;
    for conv in convs {
        if !snoozed.contains_key(conv) {
            continue;
        }
        let should_evict = if had_inbox_before.contains(&(account.clone(), conv.clone())) {
            match inbox.as_ref() {
                Some(inbox_id) => !has_active_inbox_tx(tx, account, conv, inbox_id)?,
                None => false,
            }
        } else {
            !has_non_trash_spam_message_tx(tx, account, conv)?
        };
        if should_evict {
            removed += del.execute(params![account.0, conv.0])?;
        }
    }
    Ok(removed)
}

/// Evicts stale snoozes for conversations touched by `messages` after remote sync/upsert.
pub(crate) fn evict_stale_snoozes_for_messages_tx(
    tx: &Connection,
    messages: &[Message],
    had_inbox_before: &HashSet<(AccountId, ConversationId)>,
) -> Result<usize> {
    if messages.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(0);
    }
    let mut by_account: HashMap<AccountId, HashSet<ConversationId>> = HashMap::new();
    for m in messages {
        if !m.conversation_id.0.is_empty() {
            by_account
                .entry(m.account_id.clone())
                .or_default()
                .insert(m.conversation_id.clone());
        }
    }
    let mut removed = 0;
    for (account_id, convs) in by_account {
        let active_convs: Vec<ConversationId> = convs.into_iter().collect();
        if !active_convs.is_empty() {
            removed += evict_stale_snoozes_for_conversations_tx(
                tx,
                &account_id,
                &active_convs,
                had_inbox_before,
            )?;
        }
    }
    Ok(removed)
}

/// Removes snoozes whose conversation has no messages left on this device (after server delete).
pub(crate) fn prune_empty_snoozes_tx(
    tx: &Connection,
    affected: &[(AccountId, ConversationId)],
) -> Result<usize> {
    if affected.is_empty() || !has_any_snoozes_tx(tx)? {
        return Ok(0);
    }
    let mut check = tx.prepare_cached(
        "SELECT 1 FROM messages WHERE account_id=?1 AND conversation_id=?2 LIMIT 1",
    )?;
    let mut del = tx.prepare_cached(
        "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
    )?;
    let mut removed = 0;
    for (acct, conv) in affected {
        let remaining: Option<i64> = check
            .query_row(params![acct.0, conv.0], |r| r.get(0))
            .optional()?;
        if remaining.is_none() {
            removed += del.execute(params![acct.0, conv.0])?;
        }
    }
    Ok(removed)
}

impl Store {
    /// Snoozes (or reschedules) a conversation until `wake_at`, recording the conversation's
    /// current inbound baseline so later syncs won't mistake existing mail for a new reply.
    pub fn snooze_conversation(
        &self,
        account: &AccountId,
        conversation: &ConversationId,
        wake_at: Timestamp,
    ) -> Result<ConversationSnooze> {
        self.snooze_conversation_at(account, conversation, wake_at, now())
    }

    /// Deterministic version of [`Store::snooze_conversation`] accepting an explicit `snoozed_at`.
    pub fn snooze_conversation_at(
        &self,
        account: &AccountId,
        conversation: &ConversationId,
        wake_at: Timestamp,
        snoozed_at: Timestamp,
    ) -> Result<ConversationSnooze> {
        if wake_at <= snoozed_at {
            return Err(StoreError::Invalid("Snooze time must be in the future.".into()));
        }
        self.with_tx(|tx| {
            let msgs = load_messages_with(
                tx,
                "WHERE m.account_id=?1 AND m.conversation_id=?2",
                params![account.0, conversation.0],
                false,
            )?;
            let trash_id = label_id_of_kind_tx(tx, account, LabelKind::Trash)?;
            let spam_id = label_id_of_kind_tx(tx, account, LabelKind::Spam)?;
            let (mut baseline_latest_inbound, mut baseline_message_ids, mut baseline_rfc_ids) =
                build_snooze_baseline(&msgs, trash_id.as_ref(), spam_id.as_ref());

            if let Some(existing) = load_snooze_tx(tx, account, conversation)? {
                baseline_message_ids.extend(existing.baseline_message_ids);
                baseline_rfc_ids.extend(existing.baseline_rfc_ids);
                baseline_latest_inbound = match (baseline_latest_inbound, existing.baseline_latest_inbound) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
            }

            let msg_ids_json = serde_json::to_string(&baseline_message_ids)?;
            let rfc_ids_json = serde_json::to_string(&baseline_rfc_ids)?;
            tx.execute(
                "INSERT INTO conversation_snoozes(
                    account_id, conversation_id, wake_at, snoozed_at,
                    baseline_latest_inbound, baseline_message_ids_json, baseline_rfc_ids_json
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(account_id, conversation_id) DO UPDATE SET
                    wake_at = excluded.wake_at,
                    snoozed_at = excluded.snoozed_at,
                    baseline_latest_inbound = excluded.baseline_latest_inbound,
                    baseline_message_ids_json = excluded.baseline_message_ids_json,
                    baseline_rfc_ids_json = excluded.baseline_rfc_ids_json",
                params![
                    account.0,
                    conversation.0,
                    wake_at,
                    snoozed_at,
                    baseline_latest_inbound,
                    msg_ids_json,
                    rfc_ids_json,
                ],
            )?;
            Ok(ConversationSnooze {
                account_id: account.clone(),
                conversation_id: conversation.clone(),
                wake_at,
                snoozed_at,
                baseline_latest_inbound,
                baseline_message_ids,
                baseline_rfc_ids,
            })
        })
    }

    /// Cancels an active snooze, immediately returning the conversation to Inbox.
    /// Returns `true` if a snooze row was removed.
    pub fn cancel_snooze(
        &self,
        account: &AccountId,
        conversation: &ConversationId,
    ) -> Result<bool> {
        self.with_tx(|tx| {
            let n = tx.execute(
                "DELETE FROM conversation_snoozes WHERE account_id=?1 AND conversation_id=?2",
                params![account.0, conversation.0],
            )?;
            if n > 0 {
                return_to_inbox_tx(tx, account, conversation, now())?;
            }
            Ok(n > 0)
        })
    }

    /// Returns the active snooze for `(account, conversation)`, if any.
    pub fn snooze_for(
        &self,
        account: &AccountId,
        conversation: &ConversationId,
    ) -> Result<Option<ConversationSnooze>> {
        self.with_read(|c| load_snooze_tx(c, account, conversation))
    }

    /// All active snoozes for `account`, soonest-waking first.
    pub fn snoozes_for_account(&self, account: &AccountId) -> Result<Vec<ConversationSnooze>> {
        self.with_read(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT account_id, conversation_id, wake_at, snoozed_at, baseline_latest_inbound,
                        baseline_message_ids_json, baseline_rfc_ids_json
                 FROM conversation_snoozes
                 WHERE account_id=?1
                 ORDER BY wake_at ASC, conversation_id ASC",
            )?;
            let rows = stmt.query_map([&account.0], row_to_snooze)?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Earliest upcoming snooze wake timestamp across all accounts, if any.
    pub fn next_snooze_wake(&self) -> Result<Option<Timestamp>> {
        self.with_read(|c| {
            let ts: Option<Timestamp> = c
                .query_row("SELECT MIN(wake_at) FROM conversation_snoozes", [], |r| r.get(0))?;
            Ok(ts)
        })
    }

    /// Wakes every snooze whose `wake_at <= now_ms` by atomically deleting its row and
    /// returning the awakened snoozes. Each snooze wakes at most once, and its conversation
    /// returns to the Inbox if no message of it is there.
    pub fn wake_due_snoozes(&self, now_ms: Timestamp) -> Result<Vec<ConversationSnooze>> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached(
                "SELECT account_id, conversation_id, wake_at, snoozed_at, baseline_latest_inbound,
                        baseline_message_ids_json, baseline_rfc_ids_json
                 FROM conversation_snoozes
                 WHERE wake_at <= ?1
                 ORDER BY wake_at ASC, account_id ASC, conversation_id ASC",
            )?;
            let rows = stmt.query_map([now_ms], row_to_snooze)?;
            let due: Vec<ConversationSnooze> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            if !due.is_empty() {
                tx.execute("DELETE FROM conversation_snoozes WHERE wake_at <= ?1", [now_ms])?;
            }
            for snooze in &due {
                return_to_inbox_tx(tx, &snooze.account_id, &snooze.conversation_id, now_ms)?;
            }
            Ok(due)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ListFilter, LocalChange, MailboxView};

    fn setup_account(store: &Store, id: &str, email: &str) -> Account {
        let acct = Account {
            id: AccountId::from(id),
            provider: ProviderKind::Gmail,
            display_name: id.into(),
            email: email.into(),
            created_at: 1,
        };
        store.upsert_account(&acct).unwrap();
        let labels = vec![
            Label { id: LabelId::from(format!("{id}:inbox")), account_id: acct.id.clone(), kind: LabelKind::Inbox, name: "Inbox".into(), provider_id: Some(ProviderId("INBOX".into())), color: None, sort_order: 0 },
            Label { id: LabelId::from(format!("{id}:sent")), account_id: acct.id.clone(), kind: LabelKind::Sent, name: "Sent".into(), provider_id: Some(ProviderId("SENT".into())), color: None, sort_order: 1 },
            Label { id: LabelId::from(format!("{id}:trash")), account_id: acct.id.clone(), kind: LabelKind::Trash, name: "Trash".into(), provider_id: Some(ProviderId("TRASH".into())), color: None, sort_order: 2 },
            Label { id: LabelId::from(format!("{id}:spam")), account_id: acct.id.clone(), kind: LabelKind::Spam, name: "Spam".into(), provider_id: Some(ProviderId("SPAM".into())), color: None, sort_order: 3 },
            Label { id: LabelId::from(format!("{id}:work")), account_id: acct.id.clone(), kind: LabelKind::User, name: "Work".into(), provider_id: Some(ProviderId("Label_1".into())), color: None, sort_order: 10 },
        ];
        store.replace_labels(&acct.id, &labels).unwrap();
        acct
    }

    fn make_msg(acct: &Account, id: &str, conv: &str, date: Timestamp, outgoing: bool, rfc: Option<&str>, labels: &[&str]) -> Message {
        Message {
            id: MessageId::from(id),
            account_id: acct.id.clone(),
            conversation_id: ConversationId::from(conv),
            provider_id: Some(ProviderId(format!("prov-{id}"))),
            from: if outgoing { Address::new(None, acct.email.clone()) } else { Address::new(Some("Maya".into()), "maya@example.com") },
            to: vec![Address::new(None, if outgoing { "maya@example.com" } else { acct.email.as_str() })],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: format!("Subject {conv}"),
            snippet: "Snippet".into(),
            body: Body { text: Some("Body".into()), html: None },
            date,
            is_read: false,
            is_starred: false,
            is_outgoing: outgoing,
            label_ids: labels.iter().map(|l| LabelId::from(format!("{}:{l}", acct.id.0))).collect(),
            attachments: vec![],
            rfc_message_id: rfc.map(str::to_owned),
            in_reply_to: None,
            references: vec![],
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        }
    }

    #[test]
    fn snooze_survives_restart_excludes_from_inbox_and_sorts_snoozed_soonest_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snooze.sqlite");
        let acct_id = AccountId::from("acct-a");
        let conv_late = ConversationId::from("conv-late");
        let conv_soon = ConversationId::from("conv-soon");
        let conv_open = ConversationId::from("conv-open");

        {
            let store = Store::open(&path).unwrap();
            let acct = setup_account(&store, "acct-a", "a@example.com");
            store
                .upsert_messages(&[
                    make_msg(&acct, "m1", "conv-late", 1000, false, Some("<m1@x>"), &["inbox"]),
                    make_msg(&acct, "m2", "conv-soon", 1100, false, Some("<m2@x>"), &["inbox"]),
                    make_msg(&acct, "m3", "conv-open", 1200, false, Some("<m3@x>"), &["inbox"]),
                ])
                .unwrap();
            store.snooze_conversation_at(&acct.id, &conv_late, 9000, 2000).unwrap();
            store.snooze_conversation_at(&acct.id, &conv_soon, 5000, 2000).unwrap();
        }

        // Reopen database (simulating app restart).
        let store = Store::open(&path).unwrap();
        assert_eq!(store.next_snooze_wake().unwrap(), Some(5000));
        assert_eq!(store.snoozes_for_account(&acct_id).unwrap().len(), 2);

        let index = store.mail_index(&acct_id).unwrap();
        let inbox = index.conversations("a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None);
        assert_eq!(inbox.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), vec![conv_open.clone()]);
        assert_eq!(index.view_count("a@example.com", &MailboxView::Kind(LabelKind::Inbox), None), 1, "snoozed unread mail is excluded from Inbox unread count");

        let snoozed = index.conversations("a@example.com", &MailboxView::Kind(LabelKind::Snoozed), ListFilter::All, None);
        assert_eq!(snoozed.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), vec![conv_soon.clone(), conv_late.clone()], "Snoozed view sorts soonest-waking first");
        assert_eq!(snoozed[0].snoozed_until, Some(5000));
        assert_eq!(snoozed[1].snoozed_until, Some(9000));
        assert_eq!(index.view_count("a@example.com", &MailboxView::Kind(LabelKind::Snoozed), None), 2);
    }

    #[test]
    fn snooze_wakes_once_at_deadline_and_reconnect_resync_does_not_resurrect_it() {
        let store = Store::open_in_memory().unwrap();
        let acct = setup_account(&store, "acct-a", "a@example.com");
        let conv = ConversationId::from("conv-1");
        let m1 = make_msg(&acct, "m1", "conv-1", 1000, false, Some("<m1@x>"), &["inbox"]);
        store.upsert_messages(&[m1.clone()]).unwrap();
        store.snooze_conversation_at(&acct.id, &conv, 5000, 2000).unwrap();

        // Not due yet at 4999
        assert!(store.wake_due_snoozes(4999).unwrap().is_empty());
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some());

        // Due at 5000: wakes ONCE
        let woken = store.wake_due_snoozes(5000).unwrap();
        assert_eq!(woken.len(), 1);
        assert_eq!(woken[0].conversation_id, conv);
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_none());
        assert!(store.wake_due_snoozes(6000).unwrap().is_empty(), "must not wake a second time");

        // Reconnect / resync of the same conversation does not resurrect the expired snooze
        store.merge_remote_messages(&[m1], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_none());
        let inbox = store.conversations(&acct.id, "a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap();
        assert_eq!(inbox.len(), 1);
    }

    #[test]
    fn snooze_wakes_on_new_inbound_reply_but_ignores_resync_backfill_outgoing_trash_and_spam() {
        let store = Store::open_in_memory().unwrap();
        let acct = setup_account(&store, "acct-a", "a@example.com");
        let conv = ConversationId::from("conv-1");
        let existing = make_msg(&acct, "m1", "conv-1", 1000, false, Some("<M1@Example.com>"), &["inbox"]);
        store.upsert_messages(&[existing.clone()]).unwrap();
        store.snooze_conversation_at(&acct.id, &conv, 50_000, 2000).unwrap();

        // 1. Re-syncing existing message (same id / same rfc) -> stays snoozed
        store.merge_remote_messages(&[existing.clone()], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some(), "resync of existing message must not wake");

        // 2. Re-downloaded copy with a fresh local ID but same RFC Message-ID -> stays snoozed
        let rekeyed = make_msg(&acct, "m1-new-id", "conv-1", 2500, false, Some("m1@example.com"), &["inbox"]);
        store.merge_remote_messages(&[rekeyed], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some(), "re-keyed copy with same RFC id must not wake");

        // 3. Older backfill message arriving on reconnect -> stays snoozed
        let backfill = make_msg(&acct, "m0-backfill", "conv-1", 500, false, Some("<m0@example.com>"), &["inbox"]);
        store.merge_remote_messages(&[backfill], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some(), "older backfill message must not wake");

        // 4. Outgoing reply -> stays snoozed
        let outgoing = make_msg(&acct, "m2-out", "conv-1", 3000, true, Some("<m2@example.com>"), &["sent"]);
        store.merge_remote_messages(&[outgoing], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some(), "outgoing message must not wake");

        // 5. Trashed & spam inbound messages -> stays snoozed
        let trashed = make_msg(&acct, "m3-trash", "conv-1", 3100, false, Some("<m3@example.com>"), &["trash"]);
        let spammed = make_msg(&acct, "m4-spam", "conv-1", 3200, false, Some("<m4@example.com>"), &["spam"]);
        store.merge_remote_messages(&[trashed, spammed], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_some(), "trashed/spam messages must not wake");

        // 6. Genuine new inbound reply -> wakes immediately!
        let reply = make_msg(&acct, "m5-reply", "conv-1", 3500, false, Some("<m5@example.com>"), &["inbox"]);
        store.merge_remote_messages(&[reply], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_none(), "genuine new inbound reply must wake snooze");

        let inbox = store.conversations(&acct.id, "a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, conv);
    }

    #[test]
    fn cancel_reschedule_account_isolation_and_removal_clear_snoozes() {
        let store = Store::open_in_memory().unwrap();
        let a = setup_account(&store, "acct-a", "a@example.com");
        let b = setup_account(&store, "acct-b", "b@example.com");
        let shared_conv = ConversationId::from("same-thread");

        store
            .upsert_messages(&[
                make_msg(&a, "a-m1", "same-thread", 1000, false, Some("<a1@x>"), &["inbox"]),
                make_msg(&b, "b-m1", "same-thread", 1000, false, Some("<b1@x>"), &["inbox"]),
            ])
            .unwrap();

        // Snoozing in account A does not affect same conversation_id in account B
        store.snooze_conversation_at(&a.id, &shared_conv, 5000, 2000).unwrap();
        assert!(store.snooze_for(&a.id, &shared_conv).unwrap().is_some());
        assert!(store.snooze_for(&b.id, &shared_conv).unwrap().is_none());
        assert_eq!(store.conversations(&a.id, "a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap().len(), 0);
        assert_eq!(store.conversations(&b.id, "b@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap().len(), 1);

        // Reschedule updates wake_at and preserves baseline
        let rescheduled = store.snooze_conversation_at(&a.id, &shared_conv, 8000, 2500).unwrap();
        assert_eq!(rescheduled.wake_at, 8000);
        assert!(rescheduled.baseline_message_ids.contains(&MessageId::from("a-m1")));
        assert!(store.wake_due_snoozes(6000).unwrap().is_empty(), "old deadline must no longer trigger");

        // Cancel immediately returns to Inbox
        assert!(store.cancel_snooze(&a.id, &shared_conv).unwrap());
        assert!(!store.cancel_snooze(&a.id, &shared_conv).unwrap());
        assert_eq!(store.conversations(&a.id, "a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).unwrap().len(), 1);

        // Archiving / trashing / deleting forever clears snooze so it doesn't linger in Snoozed
        store.snooze_conversation_at(&a.id, &shared_conv, 9000, 3000).unwrap();
        store.apply_change(&a.id, LocalChange::Archive { message_ids: vec![MessageId::from("a-m1")] }).unwrap();
        assert!(store.snooze_for(&a.id, &shared_conv).unwrap().is_none(), "archive clears snooze");

        store.snooze_conversation_at(&b.id, &shared_conv, 9000, 3000).unwrap();
        store.apply_change(&b.id, LocalChange::Trash { message_ids: vec![MessageId::from("b-m1")] }).unwrap();
        assert!(store.snooze_for(&b.id, &shared_conv).unwrap().is_none(), "trash clears snooze");

        // DeleteForever clears snooze
        store.upsert_messages(&[make_msg(&b, "b-m2", "conv-del", 1000, false, None, &["inbox"])]).unwrap();
        store.snooze_conversation_at(&b.id, &ConversationId::from("conv-del"), 9000, 3000).unwrap();
        store.apply_change(&b.id, LocalChange::DeleteForever { message_ids: vec![MessageId::from("b-m2")], folder: None }).unwrap();
        assert!(store.snooze_for(&b.id, &ConversationId::from("conv-del")).unwrap().is_none(), "delete forever clears snooze");
    }

    #[test]
    fn snoozed_archived_or_sent_only_conversation_returns_to_inbox_through_the_server() {
        let store = Store::open_in_memory().unwrap();
        let acct = setup_account(&store, "acct-a", "a@example.com");
        let inbox_view = MailboxView::Kind(LabelKind::Inbox);
        let inbox = LabelId::from("acct-a:inbox");
        store
            .upsert_messages(&[
                // Archived: no label left but the user's folder.
                make_msg(&acct, "arch-1", "archived", 1000, false, None, &["work"]),
                make_msg(&acct, "arch-2", "archived", 1500, false, None, &["work"]),
                make_msg(&acct, "arch-3", "archived", 1800, false, None, &["trash"]),
                // Only something the user sent.
                make_msg(&acct, "sent-1", "sent-only", 1200, true, None, &["sent"]),
                // Already in the Inbox.
                make_msg(&acct, "in-1", "in-inbox", 1300, false, None, &["inbox"]),
            ])
            .unwrap();
        for conv in ["archived", "sent-only", "in-inbox"] {
            store.snooze_conversation_at(&acct.id, &ConversationId::from(conv), 5000, 2000).unwrap();
        }

        // Waking puts the latest message outside Trash in the Inbox and queues it for the server.
        assert_eq!(store.wake_due_snoozes(5000).unwrap().len(), 3);
        let mut shown: Vec<String> = store.conversations(&acct.id, "a@example.com", &inbox_view, ListFilter::All, None).unwrap().into_iter().map(|c| c.id.0).collect();
        shown.sort();
        assert_eq!(shown, ["archived", "in-inbox", "sent-only"]);
        assert!(store.message(&MessageId::from("arch-2")).unwrap().unwrap().has_label(&inbox));
        assert!(!store.message(&MessageId::from("arch-1")).unwrap().unwrap().has_label(&inbox));
        assert!(!store.message(&MessageId::from("arch-3")).unwrap().unwrap().has_label(&inbox));
        let queued: Vec<OperationKind> = store.pending_operations(&acct.id).unwrap().into_iter().map(|op| op.kind).collect();
        assert_eq!(
            queued,
            [
                OperationKind::AddLabel { message_ids: vec![MessageId::from("arch-2")], label_id: inbox.clone() },
                OperationKind::AddLabel { message_ids: vec![MessageId::from("sent-1")], label_id: inbox.clone() },
            ]
        );

        // Cancelling a snooze ("Unsnooze") does the same.
        store.upsert_messages(&[make_msg(&acct, "late-1", "late", 1000, false, None, &["work"])]).unwrap();
        store.snooze_conversation_at(&acct.id, &ConversationId::from("late"), 9000, 2000).unwrap();
        assert!(store.cancel_snooze(&acct.id, &ConversationId::from("late")).unwrap());
        assert!(store.message(&MessageId::from("late-1")).unwrap().unwrap().has_label(&inbox));
        assert_eq!(store.pending_operations(&acct.id).unwrap().len(), 3);
    }

    #[test]
    fn waking_reply_outside_inbox_returns_snoozed_conversation_to_inbox() {
        let store = Store::open_in_memory().unwrap();
        let acct = setup_account(&store, "acct-a", "a@example.com");
        let conv = ConversationId::from("archived");
        let inbox = LabelId::from("acct-a:inbox");
        let existing = make_msg(&acct, "m1", "archived", 1000, false, Some("<m1@x>"), &["work"]);
        store.upsert_messages(&[existing]).unwrap();
        store.snooze_conversation_at(&acct.id, &conv, 50_000, 2000).unwrap();

        // A new inbound reply filed outside Inbox (e.g. by a server rule) still wakes the snooze
        // and returns the conversation to Inbox on both local state and server queue.
        let reply = make_msg(&acct, "m2-reply", "archived", 3000, false, Some("<m2@x>"), &["work"]);
        store.merge_remote_messages(&[reply], &BTreeSet::new()).unwrap();

        assert!(store.snooze_for(&acct.id, &conv).unwrap().is_none());
        assert!(store.message(&MessageId::from("m2-reply")).unwrap().unwrap().has_label(&inbox));
        let inbox_convs = store
            .conversations(&acct.id, "a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None)
            .unwrap();
        assert_eq!(inbox_convs.len(), 1);
        assert_eq!(inbox_convs[0].id, conv);
        let queued: Vec<OperationKind> = store.pending_operations(&acct.id).unwrap().into_iter().map(|op| op.kind).collect();
        assert_eq!(
            queued,
            [OperationKind::AddLabel { message_ids: vec![MessageId::from("m2-reply")], label_id: inbox }]
        );
    }

    #[test]
    fn remote_sync_preserves_snoozed_archived_or_sent_threads_unless_trashed_or_spammed() {
        let store = Store::open_in_memory().unwrap();
        let acct = setup_account(&store, "acct-a", "a@example.com");
        let arch = make_msg(&acct, "arch-1", "conv-arch", 1000, false, Some("<arch-1@x>"), &["work"]);
        let sent = make_msg(&acct, "sent-1", "conv-sent", 1200, true, Some("<sent-1@x>"), &["sent"]);
        store.upsert_messages(&[arch.clone(), sent.clone()]).unwrap();

        store.snooze_conversation_at(&acct.id, &ConversationId::from("conv-arch"), 50_000, 2000).unwrap();
        store.snooze_conversation_at(&acct.id, &ConversationId::from("conv-sent"), 50_000, 2000).unwrap();

        // Routine sync refreshes (and outgoing follow-ups in Sent) must not evict snoozes for
        // conversations that were intentionally snoozed from Archive, Sent, or a folder.
        let sent_followup = make_msg(&acct, "sent-2", "conv-sent", 3000, true, Some("<sent-2@x>"), &["sent"]);
        store.merge_remote_messages(&[arch.clone(), sent, sent_followup], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &ConversationId::from("conv-arch")).unwrap().is_some());
        assert!(store.snooze_for(&acct.id, &ConversationId::from("conv-sent")).unwrap().is_some());

        // Moving the archived conversation to Trash on the server does evict its snooze.
        let mut trashed = arch;
        trashed.label_ids = [LabelId::from("acct-a:trash")].into_iter().collect();
        store.merge_remote_messages(&[trashed], &BTreeSet::new()).unwrap();
        assert!(store.snooze_for(&acct.id, &ConversationId::from("conv-arch")).unwrap().is_none());
        assert!(store.snooze_for(&acct.id, &ConversationId::from("conv-sent")).unwrap().is_some());
    }

    #[test]
    fn mail_index_optimistic_snooze_and_apply_mirror_store() {
        let store = Store::open_in_memory().unwrap();
        let a = setup_account(&store, "acct-a", "a@example.com");
        let conv = ConversationId::from("c1");
        store.upsert_messages(&[make_msg(&a, "m1", "c1", 1000, false, None, &["inbox"])]).unwrap();

        let mut idx = store.mail_index(&a.id).unwrap();
        idx.set_snooze(conv.clone(), 5000);
        assert_eq!(idx.snoozed_until(&conv), Some(5000));
        assert!(idx.conversations("a@example.com", &MailboxView::Kind(LabelKind::Inbox), ListFilter::All, None).is_empty());
        assert_eq!(idx.conversations("a@example.com", &MailboxView::Kind(LabelKind::Snoozed), ListFilter::All, None).len(), 1);

        // Archiving clears optimistic snooze too
        idx.apply(&LocalChange::Archive { message_ids: vec![MessageId::from("m1")] });
        assert_eq!(idx.snoozed_until(&conv), None);
        assert!(idx.conversations("a@example.com", &MailboxView::Kind(LabelKind::Snoozed), ListFilter::All, None).is_empty());
    }
}
