//! Builds RFC 822 messages for sending: the Gmail API's `users.messages.send` takes the same
//! bytes SMTP does, so every provider shares this builder.

use lettre::message::header::{ContentType, Header, HeaderName, HeaderValue};
use lettre::message::{Attachment as MimeAttachment, Mailbox, MultiPart, SinglePart};
use lettre::Message as MimeMessage;
use overlook_core::*;

/// RFC 8098 §2.1 `Disposition-Notification-To` header requesting a standards-based
/// Message Disposition Notification (read receipt) from the recipient's mail client.
#[derive(Clone, Debug)]
struct DispositionNotificationTo(Mailbox);

impl Header for DispositionNotificationTo {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("Disposition-Notification-To")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self(s.parse()?))
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), self.0.to_string())
    }
}

fn push_unique_str<'a>(refs: &mut Vec<&'a str>, candidate: &'a str) {
    let trimmed = candidate.trim();
    if !trimmed.is_empty() && !refs.contains(&trimmed) {
        refs.push(trimmed);
    }
}

fn mailbox(address: &Address) -> Result<Mailbox, String> {
    let email = address.email.parse().map_err(|e| format!("invalid address “{}”: {e}", address.email))?;
    Ok(Mailbox::new(address.name.clone().filter(|n| !n.trim().is_empty()), email))
}

/// The recipients that are complete addresses.
fn finished(addresses: &[Address]) -> impl Iterator<Item = Mailbox> + '_ {
    addresses.iter().filter(|a| a.looks_valid()).filter_map(|a| mailbox(a).ok())
}

/// Returns the raw message bytes. `rfc_id` is the Message-ID (with angle brackets).
pub fn build_raw(account: &Account, draft: &Draft, in_reply_to: Option<&Message>, rfc_id: &str) -> Result<Vec<u8>, String> {
    build_raw_with_font(account, draft, in_reply_to, rfc_id, None)
}

/// Returns the raw message bytes, optionally wrapping the outgoing HTML body with `font`.
pub fn build_raw_with_font(
    account: &Account,
    draft: &Draft,
    in_reply_to: Option<&Message>,
    rfc_id: &str,
    font: Option<&OutgoingFont>,
) -> Result<Vec<u8>, String> {
    build_message(account, draft, in_reply_to, rfc_id, false, false, font)
}

/// Gmail derives its envelope from MIME headers, including Bcc.
pub fn build_gmail_raw(account: &Account, draft: &Draft, in_reply_to: Option<&Message>, rfc_id: &str) -> Result<Vec<u8>, String> {
    build_gmail_raw_with_font(account, draft, in_reply_to, rfc_id, None)
}

/// Same as [`build_gmail_raw`], optionally wrapping the outgoing HTML body with `font`.
pub fn build_gmail_raw_with_font(
    account: &Account,
    draft: &Draft,
    in_reply_to: Option<&Message>,
    rfc_id: &str,
    font: Option<&OutgoingFont>,
) -> Result<Vec<u8>, String> {
    build_message(account, draft, in_reply_to, rfc_id, false, true, font)
}

/// Drafts may have no recipient yet, or an unfinished recipient. The artificial SMTP
/// envelope satisfies lettre's send-time checks but is never serialized or submitted.
pub fn build_draft_raw(account: &Account, draft: &Draft, in_reply_to: Option<&Message>, rfc_id: &str) -> Result<Vec<u8>, String> {
    build_message(account, draft, in_reply_to, rfc_id, true, true, None)
}

fn build_message(
    account: &Account,
    draft: &Draft,
    in_reply_to: Option<&Message>,
    rfc_id: &str,
    editing: bool,
    keep_bcc: bool,
    font: Option<&OutgoingFont>,
) -> Result<Vec<u8>, String> {
    let mut builder = MimeMessage::builder()
        .from(mailbox(&Address::named(&account.display_name, &account.email))?)
        .subject(draft.subject.clone())
        .message_id(Some(rfc_id.to_owned()))
        .user_agent("Overlook".to_owned());
    if draft.request_read_receipt {
        // RFC 8098 §2.1: emit Disposition-Notification-To with the sending account's
        // address only when the user explicitly opted in on this message.
        let receipt_to = mailbox(&Address::new(None, &account.email))?;
        builder = builder.header(DispositionNotificationTo(receipt_to));
    }
    if keep_bcc { builder = builder.keep_bcc(); }
    if editing {
        // A recipient still being typed stays in the local draft only: Gmail refuses the whole
        // draft over a malformed one ("Invalid To header"). The set envelope lets a draft have
        // no recipients at all.
        builder = builder.envelope(lettre::address::Envelope::new(None, vec!["draft@invalid.example".parse().map_err(|e| format!("{e}"))?]).map_err(|e| e.to_string())?).keep_bcc();
        for mailbox in finished(&draft.to) { builder = builder.to(mailbox); }
        for mailbox in finished(&draft.cc) { builder = builder.cc(mailbox); }
        for mailbox in finished(&draft.bcc) { builder = builder.bcc(mailbox); }
    } else {
        for a in &draft.to { builder = builder.to(mailbox(a)?); }
        for a in &draft.cc { builder = builder.cc(mailbox(a)?); }
        for a in &draft.bcc { builder = builder.bcc(mailbox(a)?); }
    }
    if let Some(source) = in_reply_to {
        if let Some(id) = source.rfc_message_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.in_reply_to(id.to_owned());
            let mut refs: Vec<&str> = Vec::new();
            for r in &source.references {
                push_unique_str(&mut refs, r);
            }
            if refs.is_empty() {
                if let Some(parent) = &source.in_reply_to {
                    push_unique_str(&mut refs, parent);
                }
            }
            push_unique_str(&mut refs, id);
            builder = builder.references(refs.join(" "));
        }
    } else if let Some(original) = &draft.imported {
        if let Some(id) = original.in_reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.in_reply_to(id.to_owned());
        }
        let mut refs: Vec<&str> = Vec::new();
        for r in &original.references {
            push_unique_str(&mut refs, r);
        }
        if !refs.is_empty() {
            builder = builder.references(refs.join(" "));
        }
    }
    let bodies = overlook_core::compose::outgoing_bodies_with_font(draft, in_reply_to, font);
    let text = if bodies.text.is_empty() { "\n".to_owned() } else { bodies.text };
    let html = format!("<!DOCTYPE html><html><body>{}</body></html>", bodies.html);
    // Images the quoted original embeds travel inline, next to the HTML that refers to them.
    // One the HTML no longer refers to (the quote was left out) has no place in the message.
    let (inline, files): (Vec<&DraftAttachment>, Vec<&DraftAttachment>) = draft.attachments.iter().partition(|a| a.content_id.is_some());
    let inline: Vec<&DraftAttachment> = inline
        .into_iter()
        .filter(|a| a.content_id.as_deref().is_some_and(|cid| overlook_core::compose::embeds_content_id(&html, cid)))
        .collect();
    let total: u64 = inline.iter().chain(&files).map(|a| std::fs::metadata(&a.local_path).map(|m| m.len()).unwrap_or(a.size_bytes)).sum();
    if !overlook_core::attachment_policy::within_size_limit(total) {
        return Err(overlook_core::attachment_policy::TOO_LARGE.to_owned());
    }
    // Read and re-check at send time: covers drafts restored from storage and forwards.
    let load = |att: &DraftAttachment| -> Result<(String, Vec<u8>, ContentType), String> {
        let bytes = std::fs::read(&att.local_path).map_err(|e| format!("could not read attachment {}: {e}", att.filename))?;
        overlook_core::attachment_policy::check_outgoing(&att.filename, &bytes).map_err(|refusal| format!("{}: {refusal}", att.filename))?;
        let content_type = ContentType::parse(&att.mime_type).unwrap_or(ContentType::parse("application/octet-stream").unwrap());
        Ok((overlook_core::attachment_policy::sanitize_filename(&att.filename), bytes, content_type))
    };
    let alternative = if inline.is_empty() {
        MultiPart::alternative_plain_html(text, html)
    } else {
        let mut related = MultiPart::related().singlepart(SinglePart::html(html));
        for att in &inline {
            let (filename, bytes, content_type) = load(att)?;
            let content_id = att.content_id.clone().unwrap_or_default();
            related = related.singlepart(MimeAttachment::new_inline_with_name(content_id, filename).body(bytes, content_type));
        }
        MultiPart::alternative().singlepart(SinglePart::plain(text)).multipart(related)
    };
    let message = if files.is_empty() {
        builder.multipart(alternative)
    } else {
        let mut multipart = MultiPart::mixed().multipart(alternative);
        for att in &files {
            let (filename, bytes, content_type) = load(att)?;
            multipart = multipart.singlepart(MimeAttachment::new(filename).body(bytes, content_type));
        }
        builder.multipart(multipart)
    }
    .map_err(|e| e.to_string())?;
    Ok(message.formatted())
}

/// Rebuilds an RFC 822 message from what is stored locally. Used when the provider cannot
/// hand back the original bytes.
pub fn message_to_raw(message: &Message) -> Vec<u8> {
    let mailbox = |a: &Address| -> Option<Mailbox> { a.email.parse().ok().map(|e| Mailbox::new(a.name.clone(), e)) };
    let mut builder = MimeMessage::builder().subject(message.subject.clone()).date(std::time::UNIX_EPOCH + std::time::Duration::from_millis(message.date.max(0) as u64));
    if let Some(from) = mailbox(&message.from) {
        builder = builder.from(from);
    }
    for a in &message.to {
        if let Some(m) = mailbox(a) {
            builder = builder.to(m);
        }
    }
    for a in &message.cc {
        if let Some(m) = mailbox(a) {
            builder = builder.cc(m);
        }
    }
    if let Some(id) = &message.rfc_message_id {
        builder = builder.message_id(Some(id.clone()));
    }
    let text = message.body.text.clone().unwrap_or_else(|| message.snippet.clone());
    let built = match &message.body.html {
        Some(html) => builder.multipart(MultiPart::alternative_plain_html(text, html.clone())),
        None => builder.header(ContentType::TEXT_PLAIN).body(text),
    };
    built.map(|m| m.formatted()).unwrap_or_else(|_| format!("Subject: {}\n\n{}", message.subject, message.body.text.clone().unwrap_or_default()).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_account() -> Account {
        Account { id: AccountId::from("draft-test"), provider: ProviderKind::Gmail, display_name: "Test".into(), email: "me@example.com".into(), created_at: 0 }
    }

    #[test]
    fn a_draft_leaves_out_recipients_still_being_typed() {
        let account = draft_account();
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.to = ["jason", "jason@", "jason@mortgage", "@example.com", "Jason <jason@exam", "a b@example.com", "done@example.com"].map(|text| Address::new(None, text)).to_vec();
        draft.cc = vec![Address::new(None, "half@")];
        let raw = build_draft_raw(&account, &draft, None, "<draft@example.com>").unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let to: Vec<Option<&str>> = parsed.to().unwrap().iter().map(|a| a.address()).collect();
        assert_eq!(to, [Some("done@example.com")]);
        assert!(parsed.cc().is_none());
    }

    #[test]
    fn a_draft_encodes_each_recipient_name_on_its_own() {
        let account = draft_account();
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.to = vec![Address::new(Some("Zoë Müller".into()), "zoe@example.com"), Address::new(Some("Doe, Jane".into()), "jane@example.com")];
        let raw = build_draft_raw(&account, &draft, None, "<draft@example.com>").unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let to: Vec<(Option<&str>, Option<&str>)> = parsed.to().unwrap().iter().map(|a| (a.name(), a.address())).collect();
        assert_eq!(to, [(Some("Zoë Müller"), Some("zoe@example.com")), (Some("Doe, Jane"), Some("jane@example.com"))]);
    }

    #[test]
    fn drafts_allow_unfinished_recipients_and_keep_bcc_and_original_html() {
        let account = Account { id: AccountId::from("draft-test"), provider: ProviderKind::Gmail, display_name: "Test".into(), email: "me@example.com".into(), created_at: 0 };
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.body_text = "literal **text**".into();
        draft.imported = Some(DraftSource { text: draft.body_text.clone(), html: Some("<p>literal <b>**text**</b></p>".into()), in_reply_to: Some("<parent@example.com>".into()), references: vec!["<parent@example.com>".into()] });
        let raw = build_draft_raw(&account, &draft, None, "<draft@example.com>").unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert!(parsed.to().is_none());
        assert_eq!(parsed.body_text(0).unwrap(), "literal **text**");
        assert!(parsed.body_html(0).unwrap().contains("<b>**text**</b>"));
        draft.to = vec![Address::new(None, "unfinished")];
        draft.bcc = vec![Address::new(None, "hidden@example.com")];
        let raw = build_draft_raw(&account, &draft, None, "<draft@example.com>").unwrap();
        let text = String::from_utf8(raw).unwrap();
        assert!(!text.contains("\r\nTo:"), "an unfinished recipient stays local");
        assert!(text.contains("Bcc: hidden@example.com\r\n"));
        assert!(text.contains("In-Reply-To: <parent@example.com>"));
        draft.to = vec![Address::new(None, "friend@example.com")];
        assert!(String::from_utf8(build_gmail_raw(&account, &draft, None, "<sent@example.com>").unwrap()).unwrap().contains("Bcc: hidden@example.com"));
        assert!(!String::from_utf8(build_raw(&account, &draft, None, "<sent@example.com>").unwrap()).unwrap().contains("Bcc:"));
    }

    fn decoded_part(raw: &str, mime: &str) -> String {
        let start = raw.find(&format!("Content-Type: {mime}")).expect("MIME alternative");
        let (headers, body) = raw[start..].split_once("\r\n\r\n").expect("part headers");
        // The next MIME boundary ends the part. A "-- " signature line is not one: a boundary
        // is followed by its token, never by a space.
        let end = body.match_indices("\r\n--").find(|(i, _)| body[i + 4..].chars().next().is_some_and(|c| c != ' ')).map_or(body.len(), |(i, _)| i);
        let body = &body[..end];
        let bytes = if headers.contains("base64") {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(body.replace(['\r', '\n'], "")).unwrap()
        } else if headers.contains("quoted-printable") {
            let bytes = body.as_bytes();
            let mut decoded = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"=\r\n") { i += 3; }
                else if bytes[i] == b'=' && i + 2 < bytes.len() {
                    decoded.push(u8::from_str_radix(&body[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else { decoded.push(bytes[i]); i += 1; }
            }
            decoded
        } else { body.as_bytes().to_vec() };
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn send_time_check_refuses_a_renamed_executable_attachment() {
        let account = Account { id: AccountId::from("g1"), provider: ProviderKind::Gmail, display_name: "Synthetic".into(), email: "synthetic@example.com".into(), created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-attachment-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let attach = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            DraftAttachment { id: AttachmentId::generate(), filename: name.into(), mime_type: "image/jpeg".into(), size_bytes: bytes.len() as u64, local_path: path.to_string_lossy().into(), content_id: None }
        };
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.to = vec![Address::named("Recipient", "recipient@example.com")];
        draft.attachments = vec![attach("photo.jpg", b"\xff\xd8\xff\xe0")];
        assert!(build_raw(&account, &draft, None, "<synthetic@example.com>").is_ok());
        draft.attachments.push(attach("holiday.jpg", b"\x7fELF\x02\x01"));
        let error = build_raw(&account, &draft, None, "<synthetic@example.com>").unwrap_err();
        assert!(error.starts_with("holiday.jpg: Overlook doesn’t send programs"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn forwarded_with_logo() -> (Account, Draft, std::path::PathBuf) {
        let account = Account { id: AccountId::from("g1"), provider: ProviderKind::Gmail, display_name: "Synthetic".into(), email: "synthetic@example.com".into(), created_at: 0 };
        let dir = std::env::temp_dir().join(format!("overlook-inline-{}-{}", std::process::id(), AttachmentId::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8], mime: &str, content_id: Option<&str>| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            DraftAttachment { id: AttachmentId::generate(), filename: name.into(), mime_type: mime.into(), size_bytes: bytes.len() as u64, local_path: path.to_string_lossy().into(), content_id: content_id.map(str::to_owned) }
        };
        let mut draft = Draft::new(account.id.clone(), DraftKind::Forward, 0);
        draft.to = vec![Address::named("Recipient", "recipient@example.com")];
        draft.subject = "Fwd: Brand update".into();
        draft.body_text = "FYI".into();
        draft.include_quote = true;
        draft.in_reply_to = Some(MessageId::from("g1:1"));
        draft.attachments = vec![write("logo.png", b"\x89PNG\r\n\x1a\n", "image/png", Some("logo@brand.example")), write("plan.pdf", b"%PDF-1.7", "application/pdf", None)];
        (account, draft, dir)
    }

    fn quoted_source(html: &str) -> Message {
        Message {
            id: MessageId::from("g1:1"),
            account_id: AccountId::from("g1"),
            conversation_id: ConversationId::from("g1:t"),
            provider_id: None,
            from: Address::named("Maya Chen", "maya@northstar.example"),
            to: vec![],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: "Brand update".into(),
            snippet: String::new(),
            body: Body { html: Some(html.into()), text: None },
            date: 0,
            is_read: true,
            is_starred: false,
            is_outgoing: false,
            label_ids: Default::default(),
            attachments: vec![],
            rfc_message_id: Some("<abc@northstar.example>".into()),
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
    fn forwarded_inline_images_ride_beside_the_html_that_refers_to_them() {
        let (account, draft, dir) = forwarded_with_logo();
        let source = quoted_source("<p>New look</p><img src=\"cid:logo@brand.example\">");
        let raw = String::from_utf8(build_raw(&account, &draft, Some(&source), "<fwd@overlook.example>").unwrap()).unwrap();
        // The quote's `cid:` link resolves to a Content-ID part inside multipart/related ...
        assert!(decoded_part(&raw, "text/html").contains("cid:logo@brand.example\""), "{raw}");
        let nested = &raw[raw.find("multipart/mixed").expect("multipart/mixed")..];
        let (alternative, plain, related) = (nested.find("multipart/alternative").unwrap(), nested.find("text/plain").unwrap(), nested.find("multipart/related").unwrap());
        assert!(alternative < plain && plain < related, "mixed > alternative > (plain, related): {raw}");
        assert_eq!(raw.matches("Content-ID: <logo@brand.example>").count(), 1, "{raw}");
        assert!(raw.contains("Content-Disposition: inline"), "{raw}");
        // ... and the real file is an ordinary attachment, outside it.
        assert_eq!(raw.matches("Content-Disposition: attachment").count(), 1, "{raw}");
        assert!(raw.find("plan.pdf").unwrap() > raw.rfind("Content-ID: <logo@brand.example>").unwrap(), "{raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_signature_with_an_image_is_sent_as_html_with_the_image_inline() {
        let (account, mut draft, dir) = forwarded_with_logo();
        // Only the logo, as a signature's image; no quote, and not a forward.
        draft.attachments.retain(|a| a.content_id.is_some());
        draft.kind = DraftKind::New;
        draft.include_quote = false;
        draft.in_reply_to = None;
        draft.body_text = "See you Thursday.".into();
        draft.signature_id = Some("work".into());
        draft.signature_html = Some("<p><b>Jason Alexander</b><br>Last Refuge</p><img src=\"cid:logo@brand.example\" width=\"120\">".into());
        let raw = String::from_utf8(build_raw(&account, &draft, None, "<sig@overlook.example>").unwrap()).unwrap();

        let html = decoded_part(&raw, "text/html");
        let (body, signature) = (html.find("See you Thursday.").unwrap(), html.find("Jason Alexander").unwrap());
        assert!(body < signature && html.contains("cid:logo@brand.example"), "{html}");
        let text = decoded_part(&raw, "text/plain").replace("\r\n", "\n");
        assert!(text.starts_with("See you Thursday.\n\n-- \nJason Alexander\nLast Refuge"), "{text:?}");
        // The image rides in multipart/related, found by the Content-ID the HTML names.
        assert!(raw.contains("Content-Type: multipart/related"), "{raw}");
        assert_eq!(raw.matches("Content-ID: <logo@brand.example>").count(), 1, "{raw}");
        assert!(!raw.contains("Content-Disposition: attachment"), "it is not an attachment: {raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_images_are_left_out_when_the_html_no_longer_refers_to_them() {
        let (account, mut draft, dir) = forwarded_with_logo();
        draft.include_quote = false;
        let source = quoted_source("<p>New look</p><img src=\"cid:logo@brand.example\">");
        let raw = String::from_utf8(build_raw(&account, &draft, Some(&source), "<fwd@overlook.example>").unwrap()).unwrap();
        assert!(!raw.contains("multipart/related") && !raw.contains("Content-ID"), "{raw}");
        assert!(raw.contains("plan.pdf"), "the real attachment is kept: {raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_plain_message_with_threading() {
        let account = Account {
            id: AccountId::from("g1"),
            provider: ProviderKind::Gmail,
            display_name: "Jason Alexander".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };
        let mut draft = Draft::new(account.id.clone(), DraftKind::Reply, 0);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Re: Launch créative".into();
        draft.body_text = "Looks great — thanks!".into();
        let mut source = Message {
            id: MessageId::from("g1:1"),
            account_id: account.id.clone(),
            conversation_id: ConversationId::from("g1:t"),
            provider_id: None,
            from: Address::named("Maya Chen", "maya@northstar.example"),
            to: vec![],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: "Launch créative".into(),
            snippet: String::new(),
            body: Body::default(),
            date: 0,
            is_read: true,
            is_starred: false,
            is_outgoing: false,
            label_ids: Default::default(),
            attachments: vec![],
            rfc_message_id: Some("<abc@northstar.example>".into()),
            in_reply_to: None,
            references: Vec::new(),
            category: None,
            is_important: false,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        };
        source.in_reply_to = Some("<root@northstar.example>".into());
        let raw = String::from_utf8(build_raw(&account, &draft, Some(&source), "<d1@overlook.lastrefuge.ai>").unwrap()).unwrap();
        assert!(raw.contains("From: \"Jason Alexander\" <jason@example.com>"), "{raw}");
        assert!(raw.contains("To: \"Maya Chen\" <maya@northstar.example>"));
        assert!(raw.contains("Message-ID: <d1@overlook.lastrefuge.ai>"));
        assert!(raw.contains("In-Reply-To: <abc@northstar.example>"));
        assert!(raw.contains("References: <root@northstar.example> <abc@northstar.example>"));
        assert!(raw.contains("Subject: Re: Launch =?utf-8?b?"), "{raw}");
        assert!(raw.contains("Content-Type: multipart/alternative"), "{raw}");
        assert!(raw.contains("Content-Type: text/plain") && raw.contains("Content-Type: text/html"), "{raw}");
        assert!(raw.contains("<p>Looks great"), "{raw}");
        assert!(decoded_part(&raw, "text/plain").contains("Looks great — thanks!"));
        assert!(decoded_part(&raw, "text/html").contains("Looks great — thanks!"));

        draft.body_text = "**Café — 東京 👋**\nCrème brûlée".into();
        let raw = String::from_utf8(build_raw(&account, &draft, None, "<unicode@overlook.example>").unwrap()).unwrap();
        assert!(decoded_part(&raw, "text/plain").contains("Café — 東京 👋"));
        let html = decoded_part(&raw, "text/html");
        assert!(html.contains("<strong>Café — 東京 👋</strong><br>"), "{html}");
        assert!(html.contains("Crème brûlée"), "{html}");
    }

    #[test]
    fn read_receipt_header_is_omitted_by_default_and_emitted_only_when_opted_in() {
        let account = Account {
            id: AccountId::from("g1"),
            provider: ProviderKind::Gmail,
            display_name: "Jason Alexander".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Contract review".into();
        draft.body_text = "Please confirm receipt.".into();
        assert!(!draft.request_read_receipt, "opt-in must default to false");

        for raw_bytes in [
            build_raw(&account, &draft, None, "<default-smtp@overlook.example>").unwrap(),
            build_gmail_raw(&account, &draft, None, "<default-gmail@overlook.example>").unwrap(),
            build_draft_raw(&account, &draft, None, "<default-draft@overlook.example>").unwrap(),
        ] {
            let raw = String::from_utf8(raw_bytes).unwrap();
            assert!(
                !raw.to_ascii_lowercase().contains("disposition-notification-to"),
                "header must be absent by default: {raw}"
            );
            assert!(
                !decoded_part(&raw, "text/html").contains("<img"),
                "must never inject tracking pixels"
            );
        }

        draft.request_read_receipt = true;
        for raw_bytes in [
            build_raw(&account, &draft, None, "<optin-smtp@overlook.example>").unwrap(),
            build_gmail_raw(&account, &draft, None, "<optin-gmail@overlook.example>").unwrap(),
            build_draft_raw(&account, &draft, None, "<optin-draft@overlook.example>").unwrap(),
        ] {
            let raw = String::from_utf8(raw_bytes.clone()).unwrap();
            assert!(
                raw.contains("Disposition-Notification-To: jason@example.com\r\n"),
                "RFC 8098 header must carry the exact sending account address: {raw}"
            );
            let html = decoded_part(&raw, "text/html");
            assert!(
                !html.contains("<img"),
                "RFC 8098 read receipts must never inject tracking pixels: {html}"
            );
            // Gmail raw upload round-trips through base64url.
            let encoded = crate::gmail::mapping::base64url_encode(&raw_bytes);
            let decoded = crate::gmail::mapping::base64url_decode(&encoded);
            let parsed = mail_parser::MessageParser::default().parse(&decoded).unwrap();
            let header = parsed
                .headers()
                .iter()
                .find(|h| h.name().eq_ignore_ascii_case("Disposition-Notification-To"))
                .expect("parsed message preserves Disposition-Notification-To");
            assert_eq!(header.value().as_text(), Some("jason@example.com"));
        }
    }

    #[test]
    fn smtp_submission_preserves_disposition_notification_to_header() {
        let account = Account {
            id: AccountId::from("imap:jason@example.com"),
            provider: ProviderKind::Imap,
            display_name: "Jason Alexander".into(),
            email: "jason@example.com".into(),
            created_at: 0,
        };
        let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Wire instructions".into();
        draft.body_text = "Let me know once you see this.".into();
        draft.request_read_receipt = true;

        let raw = build_raw(&account, &draft, None, "<smtp-mdn@overlook.example>").unwrap();
        let (addr, rx) = crate::smtp::fake::serve(crate::smtp::fake::Behaviour::Normal);
        let transport = crate::smtp::Transport::new(
            ServerEndpoint::new("127.0.0.1", addr.port(), Security::None, "jason@example.com"),
            "hunter2",
        );
        transport
            .send(&account.email, &["maya@northstar.example".into()], &raw)
            .unwrap();
        let seen = rx.recv().unwrap();
        let data = String::from_utf8(seen.data.expect("SMTP DATA captured")).unwrap();
        assert!(
            data.contains("Disposition-Notification-To: jason@example.com\r\n"),
            "SMTP payload must preserve Disposition-Notification-To: {data}"
        );
    }

    #[test]
    fn depth_three_reply_chains_deduplicated_trimmed_references() {
        let account = draft_account();
        let mut draft = Draft::new(account.id.clone(), DraftKind::Reply, 0);
        draft.to = vec![Address::named("Maya Chen", "maya@northstar.example")];
        draft.subject = "Re: Brand update".into();
        draft.body_text = "Sounds good.".into();

        let mut source = quoted_source("<p>Latest</p>");
        source.rfc_message_id = Some(" <m3@northstar.example> ".into());
        source.in_reply_to = Some("<m2@northstar.example>".into());
        source.references = vec![
            " <m1@northstar.example> ".into(),
            "<m2@northstar.example>".into(),
            "".into(),
            "<m1@northstar.example>".into(),
        ];

        let raw = build_raw(&account, &draft, Some(&source), "<m4@overlook.example>").unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(parsed.in_reply_to().as_text(), Some("m3@northstar.example"));
        assert_eq!(
            parsed.references().as_text_list().unwrap(),
            vec![
                "m1@northstar.example",
                "m2@northstar.example",
                "m3@northstar.example",
            ]
        );
    }
}
