//! Structured mail search query parser, in-memory matcher, provider translator,
//! and prefix/value autocomplete helpers.

use crate::model::{Address, Label, LabelKind, Message};
use crate::time::Timestamp;
use crate::tz;
use std::ops::Range;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Recognized structured filter prefixes in mail search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchPrefix {
    From,
    To,
    Cc,
    Bcc,
    Participant,
    Subject,
    Filename,
    Has,
    Is,
    In,
    After,
    Before,
    On,
    NewerThan,
    OlderThan,
    Larger,
    Smaller,
}

impl SearchPrefix {
    /// Canonical lowercase prefix name (without trailing colon).
    pub const fn canonical(self) -> &'static str {
        match self {
            Self::From => "from",
            Self::To => "to",
            Self::Cc => "cc",
            Self::Bcc => "bcc",
            Self::Participant => "participant",
            Self::Subject => "subject",
            Self::Filename => "filename",
            Self::Has => "has",
            Self::Is => "is",
            Self::In => "in",
            Self::After => "after",
            Self::Before => "before",
            Self::On => "on",
            Self::NewerThan => "newer_than",
            Self::OlderThan => "older_than",
            Self::Larger => "larger",
            Self::Smaller => "smaller",
        }
    }

    /// Parses a prefix name (canonical or alias, case-insensitive, without colon).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "from" => Some(Self::From),
            "to" => Some(Self::To),
            "cc" => Some(Self::Cc),
            "bcc" => Some(Self::Bcc),
            "participant" | "with" => Some(Self::Participant),
            "subject" => Some(Self::Subject),
            "filename" | "file" => Some(Self::Filename),
            "has" => Some(Self::Has),
            "is" => Some(Self::Is),
            "in" | "label" | "folder" => Some(Self::In),
            "after" => Some(Self::After),
            "before" => Some(Self::Before),
            "on" | "date" => Some(Self::On),
            "newer_than" | "newer" => Some(Self::NewerThan),
            "older_than" | "older" => Some(Self::OlderThan),
            "larger" => Some(Self::Larger),
            "smaller" => Some(Self::Smaller),
            _ => None,
        }
    }

    pub const fn is_person(self) -> bool {
        matches!(self, Self::From | Self::To | Self::Cc | Self::Bcc | Self::Participant)
    }

    pub const fn spec(self) -> &'static FilterSpec {
        let mut i = 0;
        while i < ALL_FILTER_SPECS.len() {
            if matches_prefix(ALL_FILTER_SPECS[i].prefix, self) {
                return &ALL_FILTER_SPECS[i];
            }
            i += 1;
        }
        &ALL_FILTER_SPECS[0]
    }
}

const fn matches_prefix(a: SearchPrefix, b: SearchPrefix) -> bool {
    a as u8 == b as u8
}

/// Metadata for advertising and autocompleting a search filter prefix.
#[derive(Clone, Copy, Debug)]
pub struct FilterSpec {
    pub prefix: SearchPrefix,
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    pub example: &'static str,
    pub icon: &'static str,
    pub quick_start: bool,
}

pub const ALL_FILTER_SPECS: &[FilterSpec] = &[
    FilterSpec {
        prefix: SearchPrefix::From,
        canonical: "from",
        aliases: &[],
        description: "Sent by a person or address",
        example: "from:alice@example.com",
        icon: "mail",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::To,
        canonical: "to",
        aliases: &[],
        description: "Sent to a recipient or address",
        example: "to:howard.rouse@mortgageautomator.com",
        icon: "send",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::Cc,
        canonical: "cc",
        aliases: &[],
        description: "Copied (Cc) to a recipient",
        example: "cc:finance@example.com",
        icon: "mail",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::Bcc,
        canonical: "bcc",
        aliases: &[],
        description: "Blind-copied (Bcc) to a recipient",
        example: "bcc:archive@example.com",
        icon: "mail",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::Participant,
        canonical: "participant",
        aliases: &["with"],
        description: "Any sender or recipient on the message",
        example: "participant:maya@example.com",
        icon: "book-user",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::Subject,
        canonical: "subject",
        aliases: &[],
        description: "Words or phrase in the subject line",
        example: "subject:\"wire transfer\"",
        icon: "search",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::Has,
        canonical: "has",
        aliases: &[],
        description: "Messages with attachments, stars, or invites",
        example: "has:attachment",
        icon: "paperclip",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::Is,
        canonical: "is",
        aliases: &[],
        description: "Filter by unread, read, starred, sent, snoozed",
        example: "is:unread",
        icon: "star",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::In,
        canonical: "in",
        aliases: &["label", "folder"],
        description: "Mailbox or label name",
        example: "in:inbox",
        icon: "inbox",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::Filename,
        canonical: "filename",
        aliases: &["file"],
        description: "Attachment file name or extension",
        example: "filename:pdf",
        icon: "paperclip",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::After,
        canonical: "after",
        aliases: &[],
        description: "Messages on or after a date (YYYY-MM-DD, today…)",
        example: "after:2026-11-01",
        icon: "calendar",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::Before,
        canonical: "before",
        aliases: &[],
        description: "Messages before a date (YYYY-MM-DD, today…)",
        example: "before:2026-12-01",
        icon: "calendar",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::On,
        canonical: "on",
        aliases: &["date"],
        description: "Messages on a specific date, month, or year",
        example: "on:yesterday",
        icon: "calendar",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::NewerThan,
        canonical: "newer_than",
        aliases: &["newer"],
        description: "Within a recent duration (7d, 2w, 3m, 1y)",
        example: "newer_than:7d",
        icon: "clock",
        quick_start: true,
    },
    FilterSpec {
        prefix: SearchPrefix::OlderThan,
        canonical: "older_than",
        aliases: &["older"],
        description: "Older than a relative duration (30d, 6m, 1y)",
        example: "older_than:30d",
        icon: "clock",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::Larger,
        canonical: "larger",
        aliases: &[],
        description: "Messages at least a given size (500k, 5m)",
        example: "larger:5m",
        icon: "hard-drive",
        quick_start: false,
    },
    FilterSpec {
        prefix: SearchPrefix::Smaller,
        canonical: "smaller",
        aliases: &[],
        description: "Messages at most a given size (1m, 500k)",
        example: "smaller:1m",
        icon: "hard-drive",
        quick_start: false,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HasFilter {
    Attachment,
    Star,
    Invite,
}

impl HasFilter {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "attachment" | "attachments" | "file" | "files" => Some(Self::Attachment),
            "star" | "starred" => Some(Self::Star),
            "invite" | "calendar" | "event" => Some(Self::Invite),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attachment => "attachment",
            Self::Star => "star",
            Self::Invite => "invite",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsFilter {
    Unread,
    Read,
    Starred,
    Important,
    Sent,
    Snoozed,
}

impl IsFilter {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "unread" => Some(Self::Unread),
            "read" => Some(Self::Read),
            "starred" | "star" => Some(Self::Starred),
            "important" => Some(Self::Important),
            "sent" => Some(Self::Sent),
            "snoozed" | "snooze" => Some(Self::Snoozed),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Read => "read",
            Self::Starred => "starred",
            Self::Important => "important",
            Self::Sent => "sent",
            Self::Snoozed => "snoozed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchFilter {
    From { pattern: String, raw: String },
    To { pattern: String, raw: String },
    Cc { pattern: String, raw: String },
    Bcc { pattern: String, raw: String },
    Participant { pattern: String, raw: String },
    Subject { pattern: String, raw: String },
    Filename { pattern: String, raw: String },
    Has { kind: HasFilter, raw: String },
    Is { kind: IsFilter, raw: String },
    In { mailbox: String, raw: String },
    After { raw: String },
    Before { raw: String },
    On { raw: String },
    NewerThan { raw: String },
    OlderThan { raw: String },
    Larger { bytes: u64, raw: String },
    Smaller { bytes: u64, raw: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterPredicate {
    pub negated: bool,
    pub filter: SearchFilter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTextTerm {
    pub negated: bool,
    pub value: String,
    pub quoted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SearchBranch {
    pub terms: Vec<SearchTextTerm>,
    pub filters: Vec<FilterPredicate>,
}

impl SearchBranch {
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.filters.is_empty()
    }
}

/// A parsed filter chip shown under the search header so users can inspect or remove filters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveFilterChip {
    pub span: Range<usize>,
    pub negated: bool,
    pub prefix: SearchPrefix,
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ParsedSearchQuery {
    pub branches: Vec<SearchBranch>,
    pub chips: Vec<ActiveFilterChip>,
}

impl ParsedSearchQuery {
    pub fn is_empty(&self) -> bool {
        self.branches.is_empty() || self.branches.iter().all(SearchBranch::is_empty)
    }

    pub fn has_structured_filters(&self) -> bool {
        self.branches.iter().any(|b| !b.filters.is_empty())
    }

    pub fn is_plain_positive_text_only(&self) -> bool {
        self.branches.len() == 1
            && self.branches[0].filters.is_empty()
            && !self.branches[0].terms.is_empty()
            && self.branches[0].terms.iter().all(|t| !t.negated && !t.quoted)
    }

    /// Translates the parsed query into Gmail search syntax (`messages.list?q=...`).
    pub fn to_gmail_query(&self) -> String {
        self.to_gmail_query_at(crate::time::now())
    }

    /// Deterministic version of [`Self::to_gmail_query`] using `now_ms` for relative dates.
    pub fn to_gmail_query_at(&self, now_ms: Timestamp) -> String {
        let rendered: Vec<String> = self
            .branches
            .iter()
            .filter(|b| !b.is_empty())
            .map(|b| branch_to_gmail(b, now_ms))
            .collect();
        rendered.join(" OR ")
    }
}

fn branch_to_gmail(b: &SearchBranch, now_ms: Timestamp) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(b.terms.len() + b.filters.len());
    for term in &b.terms {
        let clean = term.value.replace(['"', '\0'], "");
        if clean.is_empty() {
            continue;
        }
        let body = if term.quoted || clean.contains(char::is_whitespace) {
            format!("\"{clean}\"")
        } else {
            clean
        };
        parts.push(if term.negated { format!("-{body}") } else { body });
    }
    for pred in &b.filters {
        let sign = if pred.negated { "-" } else { "" };
        let atom = match &pred.filter {
            SearchFilter::From { raw, .. } => format!("from:{}", quote_if_spaced(raw)),
            SearchFilter::To { raw, .. } => format!("to:{}", quote_if_spaced(raw)),
            SearchFilter::Cc { raw, .. } => format!("cc:{}", quote_if_spaced(raw)),
            SearchFilter::Bcc { raw, .. } => format!("bcc:{}", quote_if_spaced(raw)),
            SearchFilter::Participant { raw, .. } => {
                let v = quote_if_spaced(raw);
                format!("(from:{v} OR to:{v} OR cc:{v} OR bcc:{v})")
            }
            SearchFilter::Subject { raw, .. } => format!("subject:{}", quote_if_spaced(raw)),
            SearchFilter::Filename { raw, .. } => format!("filename:{}", quote_if_spaced(raw)),
            SearchFilter::Has { kind, .. } => match kind {
                HasFilter::Attachment => "has:attachment".to_owned(),
                HasFilter::Star => "is:starred".to_owned(),
                HasFilter::Invite => "filename:ics".to_owned(),
            },
            SearchFilter::Is { kind, .. } => match kind {
                IsFilter::Unread => "is:unread".to_owned(),
                IsFilter::Read => "is:read".to_owned(),
                IsFilter::Starred => "is:starred".to_owned(),
                IsFilter::Important => "is:important".to_owned(),
                IsFilter::Sent => "in:sent".to_owned(),
                IsFilter::Snoozed => "is:snoozed".to_owned(),
            },
            SearchFilter::In { mailbox, raw } => {
                if mailbox == "archive" {
                    "(-in:inbox -in:sent -in:trash -in:spam -in:drafts)".to_owned()
                } else {
                    format!("in:{}", quote_if_spaced(raw))
                }
            }
            SearchFilter::After { raw } => {
                if let Some((start, _)) = resolve_date_range(raw, now_ms) {
                    format!("after:{}", tz::local_date(start))
                } else {
                    format!("after:{raw}")
                }
            }
            SearchFilter::Before { raw } => {
                if let Some((start, _)) = resolve_date_range(raw, now_ms) {
                    format!("before:{}", tz::local_date(start))
                } else {
                    format!("before:{raw}")
                }
            }
            SearchFilter::On { raw } => {
                if let Some((start, end)) = resolve_date_range(raw, now_ms) {
                    format!("(after:{} before:{})", tz::local_date(start), tz::local_date(end))
                } else {
                    format!("on:{raw}")
                }
            }
            SearchFilter::NewerThan { raw } => format!("newer_than:{raw}"),
            SearchFilter::OlderThan { raw } => format!("older_than:{raw}"),
            SearchFilter::Larger { raw, .. } => format!("larger:{raw}"),
            SearchFilter::Smaller { raw, .. } => format!("smaller:{raw}"),
        };
        parts.push(format!("{sign}{atom}"));
    }
    parts.join(" ")
}

fn quote_if_spaced(raw: &str) -> String {
    let clean = raw.replace(['"', '\0'], "");
    if clean.contains(char::is_whitespace) {
        format!("\"{clean}\"")
    } else {
        clean
    }
}

/// Parses a search bar string into structured branches (`OR`) and active filter chips.
pub fn parse_query(input: &str) -> ParsedSearchQuery {
    let bytes = input.as_bytes();
    let len = input.len();
    let mut pos = 0;
    let mut branches: Vec<SearchBranch> = vec![SearchBranch::default()];
    let mut chips: Vec<ActiveFilterChip> = Vec::new();

    while pos < len {
        while pos < len && input[pos..].starts_with(char::is_whitespace) {
            pos += input[pos..].chars().next().map_or(1, char::len_utf8);
        }
        if pos >= len {
            break;
        }
        let token_start = pos;
        let mut negated = false;
        if bytes[pos] == b'-' && pos + 1 < len && !input[pos + 1..].starts_with(char::is_whitespace) {
            negated = true;
            pos += 1;
        }

        if pos < len && bytes[pos] == b'"' {
            // Quoted text phrase, optionally negated (-"...").
            pos += 1;
            let content_start = pos;
            while pos < len && bytes[pos] != b'"' {
                pos += input[pos..].chars().next().map_or(1, char::len_utf8);
            }
            let phrase = input[content_start..pos].replace('\0', "");
            if pos < len && bytes[pos] == b'"' {
                pos += 1;
            }
            if !phrase.trim().is_empty() {
                branches.last_mut().expect("at least one branch").terms.push(SearchTextTerm {
                    negated,
                    value: phrase,
                    quoted: true,
                });
            }
            continue;
        }

        // Scan unquoted token, watching for `prefix:`.
        let word_start = pos;
        let mut colon_pos: Option<usize> = None;
        let mut in_quotes = false;
        while pos < len {
            let ch = input[pos..].chars().next().unwrap();
            if ch == '"' {
                in_quotes = !in_quotes;
                pos += 1;
                continue;
            }
            if !in_quotes && ch.is_whitespace() {
                break;
            }
            if !in_quotes && ch == ':' && colon_pos.is_none() {
                let candidate = &input[word_start..pos];
                if let Some(prefix) = SearchPrefix::from_name(candidate) {
                    colon_pos = Some(pos);
                    pos += 1;
                    // Consume the value immediately following `prefix:`.
                    if pos < len && bytes[pos] == b'"' {
                        pos += 1;
                        while pos < len && bytes[pos] != b'"' {
                            pos += input[pos..].chars().next().map_or(1, char::len_utf8);
                        }
                        if pos < len && bytes[pos] == b'"' {
                            pos += 1;
                        }
                    } else {
                        while pos < len {
                            let c = input[pos..].chars().next().unwrap();
                            if c.is_whitespace() {
                                break;
                            }
                            pos += c.len_utf8();
                        }
                    }
                    let token_end = pos;
                    let raw_slice = &input[colon_pos.unwrap() + 1..token_end];
                    let raw_value = unquote_token(raw_slice);
                    if !raw_value.is_empty() {
                        if let Some(filter) = build_filter(prefix, &raw_value) {
                            let label = format!(
                                "{}{}:{}",
                                if negated { "-" } else { "" },
                                prefix.canonical(),
                                quote_if_spaced(&raw_value),
                            );
                            chips.push(ActiveFilterChip {
                                span: token_start..token_end,
                                negated,
                                prefix,
                                value: raw_value,
                                label,
                            });
                            branches.last_mut().expect("at least one branch").filters.push(FilterPredicate {
                                negated,
                                filter,
                            });
                        } else {
                            // Recognized prefix with invalid syntax (e.g. `larger:abc` mid-typing):
                            // keep as positive unmatched literal so even negated forms never match everything.
                            branches.last_mut().expect("at least one branch").terms.push(SearchTextTerm {
                                negated: false,
                                value: input[word_start..token_end].replace(['"', '\0'], ""),
                                quoted: false,
                            });
                        }
                    }
                    break;
                }
            }
            pos += ch.len_utf8();
        }

        if colon_pos.is_none() {
            let token_end = pos;
            let raw = &input[word_start..token_end];
            if !negated && raw == "OR" {
                let current = branches.last().expect("at least one branch");
                if !current.is_empty() {
                    branches.push(SearchBranch::default());
                }
            } else {
                let clean = raw.replace(['"', '\0'], "");
                if !clean.is_empty() {
                    branches.last_mut().expect("at least one branch").terms.push(SearchTextTerm {
                        negated,
                        value: clean,
                        quoted: false,
                    });
                }
            }
        }
    }

    branches.retain(|b| !b.is_empty());
    ParsedSearchQuery { branches, chips }
}

fn unquote_token(s: &str) -> String {
    let trimmed = s.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .map(|rest| rest.strip_suffix('"').unwrap_or(rest))
        .unwrap_or(trimmed);
    unquoted.replace('\0', "").trim().to_owned()
}

fn build_filter(prefix: SearchPrefix, raw: &str) -> Option<SearchFilter> {
    let clean = raw.trim();
    if clean.is_empty() {
        return None;
    }
    let pattern = clean.to_ascii_lowercase();
    match prefix {
        SearchPrefix::From => Some(SearchFilter::From { pattern, raw: clean.to_owned() }),
        SearchPrefix::To => Some(SearchFilter::To { pattern, raw: clean.to_owned() }),
        SearchPrefix::Cc => Some(SearchFilter::Cc { pattern, raw: clean.to_owned() }),
        SearchPrefix::Bcc => Some(SearchFilter::Bcc { pattern, raw: clean.to_owned() }),
        SearchPrefix::Participant => Some(SearchFilter::Participant { pattern, raw: clean.to_owned() }),
        SearchPrefix::Subject => Some(SearchFilter::Subject { pattern, raw: clean.to_owned() }),
        SearchPrefix::Filename => Some(SearchFilter::Filename { pattern, raw: clean.to_owned() }),
        SearchPrefix::Has => Some(SearchFilter::Has {
            kind: HasFilter::parse(clean)?,
            raw: clean.to_owned(),
        }),
        SearchPrefix::Is => Some(SearchFilter::Is {
            kind: IsFilter::parse(clean)?,
            raw: clean.to_owned(),
        }),
        SearchPrefix::In => Some(SearchFilter::In {
            mailbox: pattern,
            raw: clean.to_owned(),
        }),
        SearchPrefix::After => {
            resolve_date_range(clean, 0)?;
            Some(SearchFilter::After { raw: clean.to_owned() })
        }
        SearchPrefix::Before => {
            resolve_date_range(clean, 0)?;
            Some(SearchFilter::Before { raw: clean.to_owned() })
        }
        SearchPrefix::On => {
            resolve_date_range(clean, 0)?;
            Some(SearchFilter::On { raw: clean.to_owned() })
        }
        SearchPrefix::NewerThan => {
            resolve_relative_duration_ms(clean)?;
            Some(SearchFilter::NewerThan { raw: clean.to_owned() })
        }
        SearchPrefix::OlderThan => {
            resolve_relative_duration_ms(clean)?;
            Some(SearchFilter::OlderThan { raw: clean.to_owned() })
        }
        SearchPrefix::Larger => Some(SearchFilter::Larger {
            bytes: parse_size_bytes(clean)?,
            raw: clean.to_owned(),
        }),
        SearchPrefix::Smaller => Some(SearchFilter::Smaller {
            bytes: parse_size_bytes(clean)?,
            raw: clean.to_owned(),
        }),
    }
}

/// Removes `span` from `input` and normalizes surrounding whitespace cleanly.
pub fn remove_filter_span(input: &str, span: Range<usize>) -> String {
    if span.start > span.end
        || span.end > input.len()
        || !input.is_char_boundary(span.start)
        || !input.is_char_boundary(span.end)
    {
        return input.to_owned();
    }
    let before = input[..span.start].trim_end();
    let after = input[span.end..].trim_start();
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => after.to_owned(),
        (false, true) => before.to_owned(),
        (false, false) => format!("{before} {after}"),
    }
}

/// Resolves a date literal (`today`, `yesterday`, `thisweek`, `thismonth`, `YYYY-MM-DD`,
/// `YYYY/MM/DD`, `YYYY-MM`, or `YYYY`) into `[start_inclusive, end_exclusive)` in Unix ms.
pub fn resolve_date_range(raw: &str, now_ms: Timestamp) -> Option<(Timestamp, Timestamp)> {
    let lower = raw.trim().to_ascii_lowercase().replace('/', "-");
    match lower.as_str() {
        "today" => {
            let start = tz::day_start(now_ms);
            Some((start, tz::add_days(start, 1)))
        }
        "yesterday" => {
            let end = tz::day_start(now_ms);
            Some((tz::add_days(end, -1), end))
        }
        "thisweek" => {
            let start = tz::week_start(now_ms, true);
            Some((start, tz::add_days(start, 7)))
        }
        "thismonth" => {
            let start = tz::month_start(now_ms);
            Some((start, tz::add_months(start, 1)))
        }
        _ => {
            if let Some(d) = tz::parse_date(&lower) {
                let start = tz::date_start(d);
                Some((start, tz::add_days(start, 1)))
            } else if lower.len() == 7 && lower.as_bytes()[4] == b'-' {
                let d = tz::parse_date(&format!("{lower}-01"))?;
                let start = tz::date_start(d);
                Some((start, tz::add_months(start, 1)))
            } else if lower.len() == 4 && lower.chars().all(|c| c.is_ascii_digit()) {
                let d = tz::parse_date(&format!("{lower}-01-01"))?;
                let start = tz::date_start(d);
                Some((start, tz::add_months(start, 12)))
            } else {
                None
            }
        }
    }
}

/// Resolves relative durations such as `7d`, `2w`, `3m`, `1y` into milliseconds.
pub fn resolve_relative_duration_ms(raw: &str) -> Option<i64> {
    let s = raw.trim().to_ascii_lowercase();
    let (split_at, unit) = s.char_indices().next_back()?;
    if split_at == 0 || !matches!(unit, 'd' | 'w' | 'm' | 'y') {
        return None;
    }
    let count: i64 = s[..split_at].parse().ok()?;
    if count <= 0 {
        return None;
    }
    let days = match unit {
        'd' => count,
        'w' => count.checked_mul(7)?,
        'm' => count.checked_mul(30)?,
        'y' => count.checked_mul(365)?,
        _ => return None,
    };
    days.checked_mul(DAY_MS)
}

/// Parses byte size expressions like `500k`, `5m`, `10mb`, `2g`, or `1024`.
pub fn parse_size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num: u64 = s[..split].parse().ok()?;
    let unit = s[split..].trim();
    let mult = match unit {
        "" | "b" => 1u64,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        _ => return None,
    };
    num.checked_mul(mult)
}

/// Evaluates whether an in-memory `Message` matches `self` (used by `sample.rs` and tests).
impl ParsedSearchQuery {
    pub fn matches_message(
        &self,
        msg: &Message,
        owner_email: &str,
        labels: &[Label],
        is_snoozed: bool,
        now_ms: Timestamp,
    ) -> bool {
        if self.is_empty() {
            return false;
        }
        self.branches
            .iter()
            .filter(|b| !b.is_empty())
            .any(|branch| branch_matches_message(branch, msg, owner_email, labels, is_snoozed, now_ms))
    }
}

fn address_matches_pattern(addr: &Address, pattern: &str, owner_email: &str) -> bool {
    let target = if pattern == "me" && !owner_email.is_empty() {
        owner_email.to_ascii_lowercase()
    } else {
        pattern.to_owned()
    };
    addr.email.to_ascii_lowercase().contains(&target)
        || addr.name.as_deref().is_some_and(|n| n.to_ascii_lowercase().contains(&target))
}

fn branch_matches_message(
    branch: &SearchBranch,
    msg: &Message,
    owner_email: &str,
    labels: &[Label],
    is_snoozed: bool,
    now_ms: Timestamp,
) -> bool {
    let hay = lazy_haystack(msg);
    for term in &branch.terms {
        let matched = hay.contains(&term.value.to_ascii_lowercase());
        if matched == term.negated {
            return false;
        }
    }
    for pred in &branch.filters {
        if !predicate_matches_message(pred, msg, owner_email, labels, is_snoozed, now_ms) {
            return false;
        }
    }
    true
}

fn predicate_matches_message(
    pred: &FilterPredicate,
    msg: &Message,
    owner_email: &str,
    labels: &[Label],
    is_snoozed: bool,
    now_ms: Timestamp,
) -> bool {
    match filter_matches_message(&pred.filter, msg, owner_email, labels, is_snoozed, now_ms) {
        Some(matched) => matched != pred.negated,
        None => false,
    }
}

fn lazy_haystack(msg: &Message) -> String {
    let mut people = String::new();
    for a in std::iter::once(&msg.from)
        .chain(&msg.to)
        .chain(&msg.cc)
        .chain(&msg.bcc)
    {
        if let Some(n) = &a.name {
            people.push_str(n);
            people.push(' ');
        }
        people.push_str(&a.email);
        people.push(' ');
    }
    format!(
        "{} {} {} {}",
        msg.subject,
        people,
        msg.snippet,
        msg.body.text.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase()
}

fn has_label_kind(msg: &Message, labels: &[Label], kind: LabelKind) -> bool {
    msg.label_ids
        .iter()
        .any(|id| labels.iter().any(|l| &l.id == id && l.kind == kind))
}

fn filter_matches_message(
    filter: &SearchFilter,
    msg: &Message,
    owner_email: &str,
    labels: &[Label],
    is_snoozed: bool,
    now_ms: Timestamp,
) -> Option<bool> {
    let matched = match filter {
        SearchFilter::From { pattern, .. } => address_matches_pattern(&msg.from, pattern, owner_email),
        SearchFilter::To { pattern, .. } => msg.to.iter().any(|a| address_matches_pattern(a, pattern, owner_email)),
        SearchFilter::Cc { pattern, .. } => msg.cc.iter().any(|a| address_matches_pattern(a, pattern, owner_email)),
        SearchFilter::Bcc { pattern, .. } => msg.bcc.iter().any(|a| address_matches_pattern(a, pattern, owner_email)),
        SearchFilter::Participant { pattern, .. } => std::iter::once(&msg.from)
            .chain(&msg.to)
            .chain(&msg.cc)
            .chain(&msg.bcc)
            .any(|a| address_matches_pattern(a, pattern, owner_email)),
        SearchFilter::Subject { pattern, .. } => msg.subject.to_ascii_lowercase().contains(pattern),
        SearchFilter::Filename { pattern, .. } => msg
            .attachments
            .iter()
            .any(|a| a.filename.to_ascii_lowercase().contains(pattern)),
        SearchFilter::Has { kind, .. } => match kind {
            HasFilter::Attachment => msg.attachments.iter().any(|a| !a.is_inline_image()),
            HasFilter::Star => msg.is_starred,
            HasFilter::Invite => msg.invitation.is_some(),
        },
        SearchFilter::Is { kind, .. } => match kind {
            IsFilter::Unread => !msg.is_read,
            IsFilter::Read => msg.is_read,
            IsFilter::Starred => msg.is_starred,
            IsFilter::Important => msg.is_important,
            IsFilter::Sent => msg.is_outgoing || has_label_kind(msg, labels, LabelKind::Sent),
            IsFilter::Snoozed => is_snoozed,
        },
        SearchFilter::In { mailbox, .. } => match mailbox.as_str() {
            "anywhere" | "all" => true,
            "starred" => msg.is_starred,
            "snoozed" => is_snoozed,
            "inbox" => !is_snoozed && has_label_kind(msg, labels, LabelKind::Inbox) && !has_label_kind(msg, labels, LabelKind::Trash),
            "sent" => has_label_kind(msg, labels, LabelKind::Sent) && !has_label_kind(msg, labels, LabelKind::Trash),
            "drafts" => has_label_kind(msg, labels, LabelKind::Drafts) && !has_label_kind(msg, labels, LabelKind::Trash),
            "trash" => has_label_kind(msg, labels, LabelKind::Trash),
            "spam" => has_label_kind(msg, labels, LabelKind::Spam),
            "archive" => {
                let archive_folder = labels
                    .iter()
                    .find(|l| l.kind == LabelKind::Archive && l.provider_id.is_some());
                !has_label_kind(msg, labels, LabelKind::Trash)
                    && !has_label_kind(msg, labels, LabelKind::Spam)
                    && !has_label_kind(msg, labels, LabelKind::Drafts)
                    && if let Some(archive) = archive_folder {
                        msg.has_label(&archive.id) || msg.label_ids.is_empty()
                    } else {
                        !has_label_kind(msg, labels, LabelKind::Inbox)
                            && !has_label_kind(msg, labels, LabelKind::Sent)
                    }
            }
            other => msg.label_ids.iter().any(|id| {
                labels.iter().any(|l| {
                    &l.id == id
                        && l.kind == LabelKind::User
                        && (l.name.eq_ignore_ascii_case(other)
                            || l.name.to_ascii_lowercase().contains(other))
                })
            }),
        },
        SearchFilter::After { raw } => {
            let (start, _) = resolve_date_range(raw, now_ms)?;
            msg.date >= start
        }
        SearchFilter::Before { raw } => {
            let (start, _) = resolve_date_range(raw, now_ms)?;
            msg.date < start
        }
        SearchFilter::On { raw } => {
            let (start, end) = resolve_date_range(raw, now_ms)?;
            msg.date >= start && msg.date < end
        }
        SearchFilter::NewerThan { raw } => {
            let dur = resolve_relative_duration_ms(raw)?;
            msg.date >= now_ms.saturating_sub(dur)
        }
        SearchFilter::OlderThan { raw } => {
            let dur = resolve_relative_duration_ms(raw)?;
            msg.date < now_ms.saturating_sub(dur)
        }
        SearchFilter::Larger { bytes, .. } => estimated_message_bytes(msg) >= *bytes,
        SearchFilter::Smaller { bytes, .. } => estimated_message_bytes(msg) <= *bytes,
    };
    Some(matched)
}

fn estimated_message_bytes(msg: &Message) -> u64 {
    let text_len = msg.body.text.as_ref().map_or(0, String::len) as u64;
    let html_len = msg.body.html.as_ref().map_or(0, String::len) as u64;
    let att_len: u64 = msg.attachments.iter().map(|a| a.size_bytes).sum();
    text_len + html_len + att_len
}

/// Active cursor context inside the search input for showing autocomplete suggestions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchCompletion {
    /// Caret is on empty input or immediately after whitespace, ready to start a new filter.
    QuickFilters { insert_at: usize },
    /// Caret is inside an unquoted token that could complete to a filter prefix (`to:`…).
    Prefix {
        negated: bool,
        typed: String,
        token_range: Range<usize>,
    },
    /// Caret is typing the value after `<prefix>:`.
    Value {
        negated: bool,
        prefix: SearchPrefix,
        typed: String,
        token_range: Range<usize>,
    },
}

/// Determines what autocomplete (if any) applies for `(value, selection)`.
pub fn completion_context(value: &str, selection: Range<usize>) -> Option<SearchCompletion> {
    if !selection.is_empty() || selection.end > value.len() || !value.is_char_boundary(selection.end) {
        return None;
    }
    let cursor = selection.end;
    if value.trim().is_empty() {
        return Some(SearchCompletion::QuickFilters { insert_at: cursor });
    }
    // Check if the caret sits right after whitespace (outside quotes).
    let before = &value[..cursor];
    let in_quotes_before = before.bytes().filter(|&b| b == b'"').count() % 2 == 1;
    if !in_quotes_before && before.ends_with(char::is_whitespace) {
        let after_ws = value[cursor..].is_empty() || value[cursor..].starts_with(char::is_whitespace);
        if after_ws {
            return Some(SearchCompletion::QuickFilters { insert_at: cursor });
        }
    }

    // Locate the token containing `cursor`, respecting double quotes.
    let mut pos = 0;
    let len = value.len();
    while pos < len {
        while pos < len && value[pos..].starts_with(char::is_whitespace) {
            pos += value[pos..].chars().next().map_or(1, char::len_utf8);
        }
        if pos >= len || pos > cursor {
            break;
        }
        let token_start = pos;
        let mut quoted = false;
        while pos < len {
            let ch = value[pos..].chars().next().unwrap();
            if ch == '"' {
                quoted = !quoted;
            } else if !quoted && ch.is_whitespace() {
                break;
            }
            pos += ch.len_utf8();
        }
        let token_end = pos;
        if cursor >= token_start && cursor <= token_end {
            let token = &value[token_start..token_end];
            if token.starts_with('"') {
                return None;
            }
            let (negated, rest) = if let Some(after_dash) = token.strip_prefix('-') {
                (true, after_dash)
            } else {
                (false, token)
            };
            if let Some((raw_prefix, raw_val)) = rest.split_once(':') {
                let prefix = SearchPrefix::from_name(raw_prefix)?;
                let typed = raw_val
                    .strip_prefix('"')
                    .map(|s| s.strip_suffix('"').unwrap_or(s))
                    .unwrap_or(raw_val)
                    .to_owned();
                return Some(SearchCompletion::Value {
                    negated,
                    prefix,
                    typed,
                    token_range: token_start..token_end,
                });
            }
            // Don't offer filter prefixes for plain `OR` operator.
            if !negated && rest == "OR" {
                return None;
            }
            return Some(SearchCompletion::Prefix {
                negated,
                typed: rest.to_owned(),
                token_range: token_start..token_end,
            });
        }
    }
    None
}

/// Returns matching filter specs ordered with prefix matches first, then alias/description matches.
pub fn matching_filter_specs(typed: &str) -> Vec<&'static FilterSpec> {
    let needle = typed.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return ALL_FILTER_SPECS.iter().filter(|s| s.quick_start).collect();
    }
    let mut prefix_hits: Vec<&'static FilterSpec> = Vec::new();
    let mut alias_hits: Vec<&'static FilterSpec> = Vec::new();
    for spec in ALL_FILTER_SPECS {
        if spec.canonical.starts_with(&needle) {
            prefix_hits.push(spec);
        } else if spec.aliases.iter().any(|a| a.starts_with(&needle))
            || spec.canonical.contains(&needle)
        {
            alias_hits.push(spec);
        }
    }
    prefix_hits.extend(alias_hits);
    prefix_hits
}

/// Formats `(replacement_range, inserted_text)` when accepting an autocomplete suggestion.
/// Note `insert` for `QuickFilters` / `Prefix` should already include the trailing `:` (e.g. `"to:"`),
/// and for `Value` should be the raw value (e.g. `"howard.rouse@mortgageautomator.com"` or `"Work Projects"`).
pub fn format_completion_replacement(
    ctx: &SearchCompletion,
    insert: &str,
    append_space: bool,
) -> (Range<usize>, String) {
    match ctx {
        SearchCompletion::QuickFilters { insert_at } => {
            let mut text = insert.to_owned();
            if append_space && !text.ends_with(' ') {
                text.push(' ');
            }
            (*insert_at..*insert_at, text)
        }
        SearchCompletion::Prefix { negated, token_range, .. } => {
            let mut text = if *negated {
                format!("-{insert}")
            } else {
                insert.to_owned()
            };
            if append_space && !text.ends_with(' ') {
                text.push(' ');
            }
            (token_range.clone(), text)
        }
        SearchCompletion::Value {
            negated,
            prefix,
            token_range,
            ..
        } => {
            let sign = if *negated { "-" } else { "" };
            let formatted_val = quote_if_spaced(insert);
            let mut text = format!("{sign}{}:{formatted_val}", prefix.canonical());
            if append_space {
                text.push(' ');
            }
            (token_range.clone(), text)
        }
    }
}

/// Computes faint inline ghost text to display after the caret when the caret sits at the
/// end of the input and `insert` continues what was typed case-insensitively.
pub fn inline_ghost_suffix(
    value: &str,
    selection: Range<usize>,
    ctx: &SearchCompletion,
    insert: &str,
    append_space: bool,
) -> Option<String> {
    if !selection.is_empty() || selection.end != value.len() {
        return None;
    }
    match ctx {
        SearchCompletion::QuickFilters { .. } => None,
        SearchCompletion::Prefix { typed, token_range, .. } => {
            if token_range.end != value.len() || typed.is_empty() {
                return None;
            }
            let suffix = strip_prefix_ignore_case(insert, typed)?;
            let mut out = suffix.to_owned();
            if append_space {
                out.push(' ');
            }
            (!out.is_empty()).then_some(out)
        }
        SearchCompletion::Value {
            typed,
            token_range,
            ..
        } => {
            if token_range.end != value.len() || typed.is_empty() || value[token_range.clone()].contains('"') {
                return None;
            }
            let suffix = strip_prefix_ignore_case(insert, typed)?;
            if insert.contains(char::is_whitespace) {
                return None;
            }
            let mut out = suffix.to_owned();
            if append_space {
                out.push(' ');
            }
            (!out.is_empty()).then_some(out)
        }
    }
}

fn strip_prefix_ignore_case<'a>(candidate: &'a str, typed: &str) -> Option<&'a str> {
    let mut chars = candidate.char_indices();
    let mut end = 0;
    for t in typed.chars() {
        let (i, c) = chars.next()?;
        if c != t && !c.to_lowercase().eq(t.to_lowercase()) {
            return None;
        }
        end = i + c.len_utf8();
    }
    Some(&candidate[end..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attachment, Body};
    use crate::ids::{AccountId, AttachmentId, ConversationId, LabelId, MessageId};

    fn addr(name: Option<&str>, email: &str) -> Address {
        Address::new(name.map(str::to_owned), email)
    }

    fn label(id: &str, kind: LabelKind, name: &str) -> Label {
        Label {
            id: LabelId::from(id),
            account_id: AccountId::from("acct"),
            kind,
            name: name.to_owned(),
            provider_id: None,
            color: None,
            sort_order: 0,
        }
    }

    fn sample_msg() -> Message {
        Message {
            id: MessageId::from("m1"),
            account_id: AccountId::from("acct"),
            conversation_id: ConversationId::from("c1"),
            provider_id: None,
            from: addr(Some("Alice Chen"), "alice@example.com"),
            to: vec![addr(Some("Howard Rouse"), "howard.rouse@mortgageautomator.com")],
            cc: vec![addr(Some("Finance"), "finance@example.com")],
            bcc: vec![addr(None, "audit@example.com")],
            reply_to: None,
            subject: "Closing package ready".to_owned(),
            snippet: "Please review the closing disclosure".to_owned(),
            body: Body {
                text: Some("Attached is the closing disclosure PDF.".to_owned()),
                html: None,
            },
            date: tz::parse_rfc3339("2026-12-03T15:00:00Z").unwrap(),
            is_read: false,
            is_starred: true,
            is_outgoing: false,
            label_ids: [LabelId::from("lbl-inbox"), LabelId::from("lbl-work")].into_iter().collect(),
            attachments: vec![Attachment {
                id: AttachmentId::from("a1"),
                message_id: MessageId::from("m1"),
                filename: "closing-disclosure.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                size_bytes: 2 * 1024 * 1024,
                local_path: None,
                provider_id: None,
                content_id: None,
            }],
            rfc_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            category: None,
            is_important: true,
            focus_override: None,
            invitation: None,
            read_receipt: None,
        }
    }

    #[test]
    fn parses_compound_filters_quotes_negation_and_or() {
        let q = parse_query(
            "to:howard.rouse@mortgageautomator.com from:\"Alice Chen\" -has:invite subject:\"closing package\" OR is:starred",
        );
        assert_eq!(q.branches.len(), 2);
        assert_eq!(q.branches[0].filters.len(), 4);
        assert_eq!(q.branches[1].filters.len(), 1);
        assert_eq!(q.chips.len(), 5);
        assert_eq!(q.chips[0].label, "to:howard.rouse@mortgageautomator.com");
        assert_eq!(q.chips[1].label, "from:\"Alice Chen\"");
        assert!(q.chips[2].negated);
        assert_eq!(q.chips[2].label, "-has:invite");
        assert_eq!(q.chips[4].label, "is:starred");

        let gq = q.to_gmail_query();
        assert!(gq.contains("to:howard.rouse@mortgageautomator.com"));
        assert!(gq.contains("from:\"Alice Chen\""));
        assert!(gq.contains("-filename:ics"));
        assert!(gq.contains("subject:\"closing package\""));
        assert!(gq.contains(" OR is:starred"));
    }

    #[test]
    fn incomplete_prefix_is_ignored_while_keeping_earlier_filters() {
        let bare = parse_query("to:");
        assert!(bare.is_empty());

        let compound = parse_query("is:unread to:");
        assert!(!compound.is_empty());
        assert_eq!(compound.branches[0].filters.len(), 1);
        assert_eq!(compound.chips.len(), 1);
    }

    #[test]
    fn in_memory_matcher_handles_compound_filters_dates_and_sizes() {
        let msg = sample_msg();
        let labels = vec![
            label("lbl-inbox", LabelKind::Inbox, "Inbox"),
            label("lbl-work", LabelKind::User, "Work"),
        ];
        let now_ms = tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();
        let q = parse_query(
            "to:howard.rouse@mortgageautomator.com has:attachment in:work after:2026-12-01 larger:1m -from:spammer@example.com closing",
        );
        assert!(q.matches_message(&msg, "me@example.com", &labels, false, now_ms));

        let wrong_to = parse_query("to:someone.else@example.com");
        assert!(!wrong_to.matches_message(&msg, "me@example.com", &labels, false, now_ms));

        let newer = parse_query("newer_than:7d");
        assert!(newer.matches_message(&msg, "me@example.com", &labels, false, now_ms));

        let older = parse_query("older_than:7d");
        assert!(!older.matches_message(&msg, "me@example.com", &labels, false, now_ms));
    }

    #[test]
    fn autocomplete_transitions_from_prefix_to_value_and_compound_next_filter() {
        // Typing `to` -> offers Prefix("to") and inline ghost ":"
        let c1 = completion_context("to", 2..2).unwrap();
        assert_eq!(
            c1,
            SearchCompletion::Prefix {
                negated: false,
                typed: "to".into(),
                token_range: 0..2,
            }
        );
        assert_eq!(inline_ghost_suffix("to", 2..2, &c1, "to:", false).as_deref(), Some(":"));
        assert_eq!(format_completion_replacement(&c1, "to:", false), (0..2, "to:".into()));

        // Typing `to:how` -> offers Value(To, "how") and inline ghost to full email + space
        let c2 = completion_context("to:how", 6..6).unwrap();
        assert_eq!(
            c2,
            SearchCompletion::Value {
                negated: false,
                prefix: SearchPrefix::To,
                typed: "how".into(),
                token_range: 0..6,
            }
        );
        assert_eq!(
            inline_ghost_suffix("to:how", 6..6, &c2, "howard.rouse@mortgageautomator.com", true).as_deref(),
            Some("ard.rouse@mortgageautomator.com ")
        );
        assert_eq!(
            format_completion_replacement(&c2, "howard.rouse@mortgageautomator.com", true),
            (0..6, "to:howard.rouse@mortgageautomator.com ".into())
        );

        // Trailing space after completed filter opens quick filters at end for compound building.
        let s3 = "to:howard.rouse@mortgageautomator.com ";
        let c3 = completion_context(s3, s3.len()..s3.len()).unwrap();
        assert_eq!(c3, SearchCompletion::QuickFilters { insert_at: s3.len() });

        // Removing a chip removes cleanly without double spaces.
        let compound = "to:howard.rouse@mortgageautomator.com has:attachment closing";
        let parsed = parse_query(compound);
        assert_eq!(
            remove_filter_span(compound, parsed.chips[0].span.clone()),
            "has:attachment closing"
        );
        assert_eq!(
            remove_filter_span(compound, parsed.chips[1].span.clone()),
            "to:howard.rouse@mortgageautomator.com closing"
        );
    }

    #[test]
    fn date_and_size_parsers_handle_expected_units() {
        assert_eq!(parse_size_bytes("500k"), Some(500 * 1024));
        assert_eq!(parse_size_bytes("5M"), Some(5 * 1024 * 1024));
        assert_eq!(resolve_relative_duration_ms("7d"), Some(7 * DAY_MS));
        assert_eq!(resolve_relative_duration_ms("2w"), Some(14 * DAY_MS));
        assert_eq!(resolve_relative_duration_ms("7D"), Some(7 * DAY_MS));
        // Multi-byte UTF-8 inputs must return None cleanly instead of panicking on byte slicing.
        assert_eq!(resolve_relative_duration_ms("é"), None);
        assert_eq!(resolve_relative_duration_ms("7日"), None);
        assert_eq!(resolve_relative_duration_ms("éd"), None);
        assert_eq!(resolve_relative_duration_ms("日"), None);
        assert_eq!(resolve_relative_duration_ms(""), None);
        assert_eq!(resolve_relative_duration_ms("0d"), None);
        assert_eq!(resolve_relative_duration_ms("-3d"), None);
        let now_ms = tz::parse_rfc3339("2026-12-04T15:00:00Z").unwrap();
        let (start, end) = resolve_date_range("yesterday", now_ms).unwrap();
        assert_eq!(end - start, DAY_MS);
        let (m_start, m_end) = resolve_date_range("2026-11", now_ms).unwrap();
        assert_eq!(m_end - m_start, 30 * DAY_MS);
    }

    #[test]
    fn invalid_negated_dates_match_nothing() {
        let msg = sample_msg();
        let labels = vec![label("lbl-inbox", LabelKind::Inbox, "Inbox")];
        let now_ms = tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();

        for query in [
            "-after:bogus",
            "-before:not-a-date",
            "-on:garbage",
            "-newer_than:bogus",
            "-older_than:7日",
        ] {
            let parsed = parse_query(query);
            assert!(
                !parsed.matches_message(&msg, "me@example.com", &labels, false, now_ms),
                "{query} must not match"
            );
        }

        for filter in [
            SearchFilter::After { raw: "bogus".into() },
            SearchFilter::Before { raw: "bogus".into() },
            SearchFilter::On { raw: "bogus".into() },
            SearchFilter::NewerThan { raw: "7日".into() },
            SearchFilter::OlderThan { raw: "é".into() },
        ] {
            let direct = ParsedSearchQuery {
                branches: vec![SearchBranch {
                    terms: vec![],
                    filters: vec![FilterPredicate { negated: true, filter }],
                }],
                chips: vec![],
            };
            assert!(
                !direct.matches_message(&msg, "me@example.com", &labels, false, now_ms),
                "unparseable negated predicate must never invert to true"
            );
        }

        // Valid negated date filters still invert normally.
        assert!(parse_query("-after:2026-12-10").matches_message(&msg, "me@example.com", &labels, false, now_ms));
    }

    #[test]
    fn in_filter_uses_exact_system_labels_archive_semantics_and_snooze_exclusion() {
        let now_ms = tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();
        let mut archive_folder = label("lbl-archive", LabelKind::Archive, "Archive");
        archive_folder.provider_id = Some(crate::ids::ProviderId("Archive".into()));

        let gmail_labels = vec![
            label("lbl-inbox", LabelKind::Inbox, "Inbox"),
            label("lbl-sent", LabelKind::Sent, "Sent"),
            label("lbl-trash", LabelKind::Trash, "Trash"),
            label("lbl-spam", LabelKind::Spam, "Spam"),
            label("lbl-drafts", LabelKind::Drafts, "Drafts"),
            label("lbl-consent", LabelKind::User, "Consent"),
            label("lbl-not-spam", LabelKind::User, "Not Spam"),
            label("lbl-inbox-backup", LabelKind::User, "Inbox Backup"),
        ];

        let mut consent_msg = sample_msg();
        consent_msg.label_ids = [LabelId::from("lbl-consent")].into_iter().collect();
        assert!(!parse_query("in:sent").matches_message(&consent_msg, "me@example.com", &gmail_labels, false, now_ms));
        assert!(parse_query("in:consent").matches_message(&consent_msg, "me@example.com", &gmail_labels, false, now_ms));

        let mut not_spam_msg = sample_msg();
        not_spam_msg.label_ids = [LabelId::from("lbl-not-spam")].into_iter().collect();
        assert!(!parse_query("in:spam").matches_message(&not_spam_msg, "me@example.com", &gmail_labels, false, now_ms));

        let mut inbox_backup_msg = sample_msg();
        inbox_backup_msg.label_ids = [LabelId::from("lbl-inbox-backup")].into_iter().collect();
        assert!(!parse_query("in:inbox").matches_message(&inbox_backup_msg, "me@example.com", &gmail_labels, false, now_ms));

        // Snoozed conversations are excluded from in:inbox.
        let inbox_msg = sample_msg();
        assert!(parse_query("in:inbox").matches_message(&inbox_msg, "me@example.com", &gmail_labels, false, now_ms));
        assert!(!parse_query("in:inbox").matches_message(&inbox_msg, "me@example.com", &gmail_labels, true, now_ms));
        assert!(parse_query("in:snoozed").matches_message(&inbox_msg, "me@example.com", &gmail_labels, true, now_ms));

        // Sent-only mail is excluded from in:archive.
        let mut sent_only = sample_msg();
        sent_only.label_ids = [LabelId::from("lbl-sent")].into_iter().collect();
        assert!(!parse_query("in:archive").matches_message(&sent_only, "me@example.com", &gmail_labels, false, now_ms));

        // Gmail: custom-folder-only mail is in archive; IMAP with server Archive folder: excluded.
        assert!(parse_query("in:archive").matches_message(&consent_msg, "me@example.com", &gmail_labels, false, now_ms));
        let mut imap_labels = gmail_labels;
        imap_labels.push(archive_folder);
        assert!(!parse_query("in:archive").matches_message(&consent_msg, "me@example.com", &imap_labels, false, now_ms));
        let mut archived_msg = sample_msg();
        archived_msg.label_ids = [LabelId::from("lbl-archive")].into_iter().collect();
        assert!(parse_query("in:archive").matches_message(&archived_msg, "me@example.com", &imap_labels, false, now_ms));
    }

    #[test]
    fn to_gmail_query_translates_relative_dates_archive_and_participant_bcc() {
        let now_ms = tz::parse_rfc3339("2026-12-04T12:00:00Z").unwrap();
        let today = tz::local_date(now_ms);
        let tomorrow = tz::local_date(tz::add_days(tz::day_start(now_ms), 1));
        let yesterday = tz::local_date(tz::add_days(tz::day_start(now_ms), -1));

        assert_eq!(
            parse_query("participant:alice@example.com").to_gmail_query_at(now_ms),
            "(from:alice@example.com OR to:alice@example.com OR cc:alice@example.com OR bcc:alice@example.com)"
        );
        assert_eq!(
            parse_query("in:archive").to_gmail_query_at(now_ms),
            "(-in:inbox -in:sent -in:trash -in:spam -in:drafts)"
        );
        assert_eq!(
            parse_query("on:today").to_gmail_query_at(now_ms),
            format!("(after:{today} before:{tomorrow})")
        );
        assert_eq!(
            parse_query("on:2026-11").to_gmail_query_at(now_ms),
            "(after:2026-11-01 before:2026-12-01)"
        );
        assert_eq!(
            parse_query("after:today").to_gmail_query_at(now_ms),
            format!("after:{today}")
        );
        assert_eq!(
            parse_query("before:yesterday").to_gmail_query_at(now_ms),
            format!("before:{yesterday}")
        );
    }
}
