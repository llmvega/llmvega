//! Built-in guardrails: checks that run inside the gateway, with no network call, in microseconds.
//! Personal data (emails, phone numbers, card numbers with their checksum, IBANs with theirs, US
//! social security numbers, IP addresses), secrets (cloud and API keys, private keys, JWTs), words
//! of your own, and which tools a request may declare or an answer call. Each finding blocks, or is
//! masked as `[EMAIL]`, `[CARD]` and so on. Hand-written scanners, so no pattern library is needed.

use serde::{Deserialize, Serialize};

use crate::{CheckRequest, Verdict};

/// Kinds of personal data found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entity {
    Email,
    Phone,
    CreditCard,
    Iban,
    UsSsn,
    IpAddress,
}

impl Entity {
    pub const ALL: [Entity; 6] =
        [Entity::Email, Entity::Phone, Entity::CreditCard, Entity::Iban, Entity::UsSsn, Entity::IpAddress];

    fn mask(self) -> &'static str {
        match self {
            Entity::Email => "[EMAIL]",
            Entity::Phone => "[PHONE]",
            Entity::CreditCard => "[CARD]",
            Entity::Iban => "[IBAN]",
            Entity::UsSsn => "[SSN]",
            Entity::IpAddress => "[IP]",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Entity::Email => "email",
            Entity::Phone => "phone",
            Entity::CreditCard => "credit_card",
            Entity::Iban => "iban",
            Entity::UsSsn => "us_ssn",
            Entity::IpAddress => "ip_address",
        }
    }
}

/// What a finding does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Block,
    Mask,
}

/// The checks of one built-in guardrail; any may be left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BuiltinSettings {
    pub pii: Option<(Vec<Entity>, Action)>,
    pub secrets: Option<Action>,
    /// Words or phrases, whether case matters, and what to do.
    pub keywords: Option<(Vec<String>, bool, Action)>,
    /// Tools allowed (empty: any not denied) and denied.
    pub tools: Option<(Vec<String>, Vec<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
    mask: &'static str,
    what: String,
    action: Action,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `start..end` of `s` stands on its own: not glued to letters or digits either side.
fn bounded(s: &[u8], start: usize, end: usize) -> bool {
    (start == 0 || !s[start - 1].is_ascii_alphanumeric()) && (end >= s.len() || !s[end].is_ascii_alphanumeric())
}

fn emails(s: &[u8], out: &mut Vec<(usize, usize)>) {
    let local = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let domain = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    for (at, _) in s.iter().enumerate().filter(|(_, b)| **b == b'@') {
        let mut start = at;
        while start > 0 && local(s[start - 1]) {
            start -= 1;
        }
        let mut end = at + 1;
        while end < s.len() && domain(s[end]) {
            end += 1;
        }
        while end > at + 1 && s[end - 1] == b'.' {
            end -= 1;
        }
        let host = &s[at + 1..end];
        let Some(dot) = host.iter().rposition(|b| *b == b'.') else { continue };
        let tld = &host[dot + 1..];
        if start < at && dot > 0 && tld.len() >= 2 && tld.iter().all(u8::is_ascii_alphabetic) {
            out.push((start, end));
        }
    }
}

/// Runs of digits joined by single spaces, hyphens, dots or brackets, with an optional leading `+`.
fn digit_runs(s: &[u8]) -> Vec<(usize, usize, String, bool)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let plus = s[i] == b'+' && i + 1 < s.len() && s[i + 1].is_ascii_digit();
        let open = s[i] == b'(' && i + 1 < s.len() && s[i + 1].is_ascii_digit();
        if !(s[i].is_ascii_digit() || plus || open) || (i > 0 && (s[i - 1].is_ascii_alphanumeric())) {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = String::new();
        let mut separated = false;
        let mut j = i + usize::from(plus || open);
        if open {
            separated = true;
        }
        let mut last_digit = j;
        while j < s.len() {
            let b = s[j];
            if b.is_ascii_digit() {
                digits.push(b as char);
                j += 1;
                last_digit = j;
            } else if b" -.()".contains(&b)
                && j + 1 < s.len()
                && (s[j + 1].is_ascii_digit()
                    || (b == b')' && s[j + 1] == b' ')
                    || (b != b'(' && b != b')' && s[j + 1] == b'('))
            {
                separated = true;
                j += 1;
            } else {
                break;
            }
        }
        if !digits.is_empty() {
            out.push((start, last_digit, digits, separated || plus));
        }
        i = last_digit.max(start + 1);
    }
    out
}

fn luhn(digits: &str) -> bool {
    let mut sum = 0;
    for (i, d) in digits.bytes().rev().enumerate() {
        let mut n = u32::from(d - b'0');
        if i % 2 == 1 {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
    }
    sum % 10 == 0
}

fn ssn(s: &[u8], start: usize, end: usize) -> bool {
    let t = &s[start..end];
    if t.len() != 11 || t[3] != b'-' || t[6] != b'-' {
        return false;
    }
    let part = |a: usize, b: usize| std::str::from_utf8(&t[a..b]).ok().and_then(|p| p.parse::<u32>().ok());
    match (part(0, 3), part(4, 6), part(7, 11)) {
        (Some(area), Some(group), Some(serial)) => area != 0 && area != 666 && area < 900 && group != 0 && serial != 0,
        _ => false,
    }
}

fn ipv4(s: &[u8], out: &mut Vec<(usize, usize)>) {
    let mut i = 0;
    while i < s.len() {
        if !s[i].is_ascii_digit() || (i > 0 && (s[i - 1].is_ascii_alphanumeric() || s[i - 1] == b'.')) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut parts = 0;
        let mut valid = true;
        loop {
            let begin = j;
            while j < s.len() && s[j].is_ascii_digit() && j - begin < 4 {
                j += 1;
            }
            let n: Option<u32> = std::str::from_utf8(&s[begin..j]).ok().and_then(|p| p.parse().ok());
            if j == begin || j - begin > 3 || n.is_none_or(|n| n > 255) {
                valid = false;
                break;
            }
            parts += 1;
            if parts == 4 || j >= s.len() || s[j] != b'.' || !s.get(j + 1).is_some_and(u8::is_ascii_digit) {
                break;
            }
            j += 1;
        }
        if valid
            && parts == 4
            && (j >= s.len()
                || !(s[j].is_ascii_alphanumeric() || s[j] == b'.' && s.get(j + 1).is_some_and(u8::is_ascii_digit)))
        {
            out.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
}

fn iban_valid(compact: &str) -> bool {
    let (head, tail) = compact.split_at(4);
    let mut remainder: u32 = 0;
    for c in tail.chars().chain(head.chars()) {
        let value = match c {
            '0'..='9' => c as u32 - '0' as u32,
            'A'..='Z' => c as u32 - 'A' as u32 + 10,
            _ => return false,
        };
        for digit in value.to_string().chars() {
            remainder = (remainder * 10 + digit.to_digit(10).unwrap_or(0)) % 97;
        }
    }
    remainder == 1
}

fn ibans(s: &[u8], out: &mut Vec<(usize, usize)>) {
    let mut i = 0;
    while i + 4 <= s.len() {
        let starts = s[i].is_ascii_uppercase()
            && s[i + 1].is_ascii_uppercase()
            && s[i + 2].is_ascii_digit()
            && s[i + 3].is_ascii_digit()
            && (i == 0 || !s[i - 1].is_ascii_alphanumeric());
        if !starts {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut compact = String::new();
        while j < s.len() {
            if s[j].is_ascii_uppercase() || s[j].is_ascii_digit() {
                compact.push(s[j] as char);
                j += 1;
            } else if s[j] == b' '
                && j + 1 < s.len()
                && (s[j + 1].is_ascii_uppercase() || s[j + 1].is_ascii_digit())
                && compact.len().is_multiple_of(4)
            {
                j += 1;
            } else {
                break;
            }
        }
        if (15..=34).contains(&compact.len()) && iban_valid(&compact) && bounded(s, i, j) {
            out.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
}

fn pii(s: &[u8], entities: &[Entity], action: Action, out: &mut Vec<Span>) {
    let want = |e: Entity| entities.is_empty() || entities.contains(&e);
    let mut push = |range: (usize, usize), e: Entity| {
        out.push(Span { start: range.0, end: range.1, mask: e.mask(), what: e.as_str().into(), action });
    };
    if want(Entity::Email) {
        let mut found = Vec::new();
        emails(s, &mut found);
        found.into_iter().for_each(|r| push(r, Entity::Email));
    }
    if want(Entity::IpAddress) {
        let mut found = Vec::new();
        ipv4(s, &mut found);
        found.into_iter().for_each(|r| push(r, Entity::IpAddress));
    }
    if want(Entity::Iban) {
        let mut found = Vec::new();
        ibans(s, &mut found);
        found.into_iter().for_each(|r| push(r, Entity::Iban));
    }
    for (start, end, digits, separated) in digit_runs(s) {
        if !bounded(s, start, end) {
            continue;
        }
        if want(Entity::UsSsn) && ssn(s, start, end) {
            push((start, end), Entity::UsSsn);
        } else if want(Entity::CreditCard) && (13..=19).contains(&digits.len()) && luhn(&digits) {
            push((start, end), Entity::CreditCard);
        } else if want(Entity::Phone) && separated && (10..=15).contains(&digits.len()) {
            push((start, end), Entity::Phone);
        }
    }
}

/// Secrets by their known prefixes and shapes: (prefix, allowed characters, least and most length
/// after the prefix).
const SECRETS: &[(&str, &str, usize, usize)] = &[
    ("AKIA", "upper_digit", 16, 16),
    ("ASIA", "upper_digit", 16, 16),
    ("ghp_", "alnum", 36, 255),
    ("gho_", "alnum", 36, 255),
    ("ghu_", "alnum", 36, 255),
    ("ghs_", "alnum", 36, 255),
    ("ghr_", "alnum", 36, 255),
    ("github_pat_", "token", 22, 255),
    ("xoxb-", "token", 10, 255),
    ("xoxp-", "token", 10, 255),
    ("xoxa-", "token", 10, 255),
    ("xoxr-", "token", 10, 255),
    ("xoxs-", "token", 10, 255),
    ("sk_live_", "alnum", 24, 255),
    ("rk_live_", "alnum", 24, 255),
    ("AIza", "token", 35, 35),
    ("sk-", "token", 20, 255),
];

fn allowed(class: &str, b: u8) -> bool {
    match class {
        "upper_digit" => b.is_ascii_uppercase() || b.is_ascii_digit(),
        "alnum" => b.is_ascii_alphanumeric(),
        _ => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
    }
}

fn secrets(s: &[u8], action: Action, out: &mut Vec<Span>) {
    let text = String::from_utf8_lossy(s);
    let mut push = |start: usize, end: usize| {
        out.push(Span { start, end, mask: "[SECRET]", what: "secret".into(), action });
    };
    for (prefix, class, least, most) in SECRETS {
        let mut from = 0;
        while let Some(at) = text[from..].find(prefix) {
            let start = from + at;
            from = start + prefix.len();
            if start > 0 && is_word(s[start - 1]) {
                continue;
            }
            let mut end = from;
            while end < s.len() && allowed(class, s[end]) {
                end += 1;
            }
            let len = end - from;
            if len >= *least && len <= *most && (end >= s.len() || !is_word(s[end])) {
                push(start, end);
                from = end;
            }
        }
    }
    // JWTs: three base64url segments, the first a JSON header.
    let mut from = 0;
    while let Some(at) = text[from..].find("eyJ") {
        let start = from + at;
        from = start + 3;
        let segment = |mut i: usize| {
            let begin = i;
            while i < s.len() && (s[i].is_ascii_alphanumeric() || s[i] == b'_' || s[i] == b'-') {
                i += 1;
            }
            (i - begin, i)
        };
        let (a, i) = segment(start);
        if a < 10 || i >= s.len() || s[i] != b'.' {
            continue;
        }
        let (b, j) = segment(i + 1);
        if b < 10 || j >= s.len() || s[j] != b'.' {
            continue;
        }
        let (c, k) = segment(j + 1);
        if c >= 10 {
            push(start, k);
            from = k;
        }
    }
    // Private keys, through their end marker where there is one.
    let mut from = 0;
    while let Some(at) = text[from..].find("-----BEGIN ") {
        let start = from + at;
        let header_end = text[start..].find("-----\n").or_else(|| text[start + 11..].find("-----").map(|e| e + 11));
        let Some(header_len) = header_end else { break };
        let header = &text[start..start + header_len];
        from = start + header_len + 5;
        if !header.ends_with("PRIVATE KEY") {
            continue;
        }
        let end = text[from..].find("-----END ").and_then(|e| {
            let tail = from + e;
            text[tail + 9..].find("-----").map(|f| tail + 9 + f + 5)
        });
        let end = end.unwrap_or(from);
        push(start, end);
        from = end;
    }
}

fn keywords(s: &str, words: &[String], case_sensitive: bool, action: Action, out: &mut Vec<Span>) {
    let hay = if case_sensitive { s.to_string() } else { s.to_lowercase() };
    // Lower-casing can change lengths outside ASCII; only then fall back to an exact search.
    let same_shape = hay.len() == s.len();
    for word in words.iter().filter(|w| !w.is_empty()) {
        let needle = if case_sensitive || !same_shape { word.clone() } else { word.to_lowercase() };
        let haystack = if same_shape { hay.as_str() } else { s };
        let bytes = haystack.as_bytes();
        let mut from = 0;
        while let Some(at) = haystack[from..].find(&needle) {
            let start = from + at;
            let end = start + needle.len();
            from = end;
            let left = start == 0 || !is_word(bytes[start - 1]);
            let right = end >= bytes.len() || !is_word(bytes[end]);
            if left && right {
                out.push(Span { start, end, mask: "[REDACTED]", what: format!("the word `{word}`"), action });
            }
        }
    }
}

/// Removes spans inside or overlapping an earlier, longer one.
fn settle(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut out: Vec<Span> = Vec::new();
    for span in spans {
        if out.last().is_some_and(|last| span.start < last.end) {
            continue;
        }
        out.push(span);
    }
    out
}

impl BuiltinSettings {
    /// The same checks with every finding masked rather than blocked, and no tool rules: for what
    /// is kept in logs, where nothing can be refused any more.
    pub fn masking_only(&self) -> Self {
        Self {
            pii: self.pii.as_ref().map(|(e, _)| (e.clone(), Action::Mask)),
            secrets: self.secrets.map(|_| Action::Mask),
            keywords: self.keywords.as_ref().map(|(w, c, _)| (w.clone(), *c, Action::Mask)),
            tools: None,
        }
    }
}

/// `text` with what `settings` finds masked, or `None` where it finds nothing.
pub fn mask_text(settings: &BuiltinSettings, text: &str) -> Option<String> {
    let request = CheckRequest {
        schema: crate::SCHEMA.into(),
        phase: crate::Phase::PostCall,
        streaming: false,
        texts: vec![crate::Text { role: "input".into(), text: text.to_string() }],
        tools: vec![],
        context: crate::CheckContext::default(),
    };
    match check(&settings.masking_only(), &request) {
        Verdict::Mask { mut texts } => texts.pop().flatten(),
        _ => None,
    }
}

/// What a built-in guardrail makes of a check.
pub fn check(settings: &BuiltinSettings, request: &CheckRequest) -> Verdict {
    if let Some((allow, deny)) = &settings.tools {
        for tool in &request.tools {
            if deny.contains(tool) || (!allow.is_empty() && !allow.contains(tool)) {
                return Verdict::Block { reason: Some(format!("the tool `{tool}` is not allowed")) };
            }
        }
    }
    let mut masked: Vec<Option<String>> = Vec::with_capacity(request.texts.len());
    let mut any_masked = false;
    for text in &request.texts {
        let s = text.text.as_bytes();
        let mut spans = Vec::new();
        if let Some((entities, action)) = &settings.pii {
            pii(s, entities, *action, &mut spans);
        }
        if let Some(action) = settings.secrets {
            secrets(s, action, &mut spans);
        }
        if let Some((words, case_sensitive, action)) = &settings.keywords {
            keywords(&text.text, words, *case_sensitive, *action, &mut spans);
        }
        let spans = settle(spans);
        if let Some(blocking) = spans.iter().find(|s| s.action == Action::Block) {
            return Verdict::Block { reason: Some(format!("it contains {}", describe(&blocking.what))) };
        }
        if spans.is_empty() {
            masked.push(None);
            continue;
        }
        let mut out = text.text.clone();
        for span in spans.iter().rev() {
            if out.is_char_boundary(span.start) && out.is_char_boundary(span.end) {
                out.replace_range(span.start..span.end, span.mask);
            }
        }
        any_masked = true;
        masked.push(Some(out));
    }
    if any_masked { Verdict::Mask { texts: masked } } else { Verdict::Allow }
}

fn describe(what: &str) -> String {
    match what {
        "email" => "an email address".into(),
        "phone" => "a phone number".into(),
        "credit_card" => "a card number".into(),
        "iban" => "a bank account number (IBAN)".into(),
        "us_ssn" => "a social security number".into(),
        "ip_address" => "an IP address".into(),
        "secret" => "what looks like a secret or credential".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckContext, Phase, Text};

    fn ask(texts: &[&str], tools: &[&str]) -> CheckRequest {
        CheckRequest {
            schema: crate::SCHEMA.into(),
            phase: Phase::PreCall,
            streaming: false,
            texts: texts.iter().map(|t| Text { role: "user".into(), text: t.to_string() }).collect(),
            tools: tools.iter().map(|t| t.to_string()).collect(),
            context: CheckContext::default(),
        }
    }

    #[test]
    fn for_logs_everything_found_is_masked_and_nothing_blocks() {
        let blocking = BuiltinSettings {
            pii: Some((vec![Entity::Email], Action::Block)),
            keywords: Some((vec!["Project X".into()], false, Action::Block)),
            tools: Some((vec![], vec!["shell".into()])),
            ..Default::default()
        };
        assert_eq!(
            mask_text(&blocking, "mail a@b.example about project x").as_deref(),
            Some("mail [EMAIL] about [REDACTED]")
        );
        assert_eq!(mask_text(&blocking, "nothing here"), None);
    }

    fn masked(settings: &BuiltinSettings, text: &str) -> String {
        match check(settings, &ask(&[text], &[])) {
            Verdict::Mask { texts } => texts[0].clone().unwrap(),
            Verdict::Allow => text.to_string(),
            other => panic!("{other:?}"),
        }
    }

    fn mask_pii() -> BuiltinSettings {
        BuiltinSettings { pii: Some((vec![], Action::Mask)), ..Default::default() }
    }

    #[test]
    fn personal_data_is_found_and_masked() {
        let s = mask_pii();
        assert_eq!(masked(&s, "mail jane.doe+x@example.co.uk now"), "mail [EMAIL] now");
        assert_eq!(masked(&s, "card 4111 1111 1111 1111."), "card [CARD].");
        assert_eq!(masked(&s, "card 4111-1111-1111-1112"), "card 4111-1111-1111-1112", "fails its checksum");
        assert_eq!(masked(&s, "ssn 123-45-6789"), "ssn [SSN]");
        assert_eq!(masked(&s, "ssn 000-45-6789"), "ssn 000-45-6789", "not a valid area");
        assert_eq!(masked(&s, "call +1 (415) 555-0100 today"), "call [PHONE] today");
        assert_eq!(masked(&s, "call 415-555-0100"), "call [PHONE]");
        assert_eq!(masked(&s, "from 192.168.1.20 and 10.0.0.1"), "from [IP] and [IP]");
        assert_eq!(masked(&s, "version 1.2.3.400"), "version 1.2.3.400", "not an address");
        assert_eq!(masked(&s, "pay GB82 WEST 1234 5698 7654 32 please"), "pay [IBAN] please");
        assert_eq!(masked(&s, "pay GB82WEST12345698765432"), "pay [IBAN]");
        assert_eq!(masked(&s, "pay GB83WEST12345698765432"), "pay GB83WEST12345698765432", "fails its checksum");
        assert_eq!(masked(&s, "order 12345 in 2026, 3 items"), "order 12345 in 2026, 3 items", "ordinary numbers stay");
    }

    #[test]
    fn only_the_chosen_kinds_are_looked_for() {
        let emails_only = BuiltinSettings { pii: Some((vec![Entity::Email], Action::Mask)), ..Default::default() };
        assert_eq!(masked(&emails_only, "a@b.io 4111111111111111"), "[EMAIL] 4111111111111111");
    }

    #[test]
    fn secrets_are_found_by_their_shape() {
        let s = BuiltinSettings { secrets: Some(Action::Mask), ..Default::default() };
        assert_eq!(masked(&s, "key AKIAIOSFODNN7EXAMPLE end"), "key [SECRET] end");
        assert_eq!(masked(&s, "token ghp_0123456789abcdefghijABCDEFGHIJ012345"), "token [SECRET]");
        assert_eq!(masked(&s, "use sk-proj-abcdefghijklmnopqrstuvwx"), "use [SECRET]");
        assert_eq!(masked(&s, "use sk-lv-AbCdEfGhIjKlMnOpQrStUv"), "use [SECRET]", "gateway keys too");
        assert_eq!(masked(&s, "a task-runner here"), "a task-runner here", "words are not keys");
        assert_eq!(
            masked(
                &s,
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U ok"
            ),
            "jwt [SECRET] ok"
        );
        assert_eq!(
            masked(&s, "x -----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY----- y"),
            "x [SECRET] y"
        );
        assert_eq!(masked(&s, "-----BEGIN CERTIFICATE-----"), "-----BEGIN CERTIFICATE-----", "certificates are public");
    }

    #[test]
    fn words_of_your_own_are_whole_words_and_ignore_case_unless_asked() {
        let s = BuiltinSettings {
            keywords: Some((vec!["Project X".into(), "acme".into()], false, Action::Mask)),
            ..Default::default()
        };
        assert_eq!(masked(&s, "about project x and ACME"), "about [REDACTED] and [REDACTED]");
        assert_eq!(masked(&s, "acmeville"), "acmeville", "not inside other words");
        let strict =
            BuiltinSettings { keywords: Some((vec!["ACME".into()], true, Action::Block)), ..Default::default() };
        assert_eq!(check(&strict, &ask(&["acme"], &[])), Verdict::Allow);
        assert!(matches!(check(&strict, &ask(&["ACME rules"], &[])), Verdict::Block { .. }));
    }

    #[test]
    fn a_block_says_what_was_found_and_wins_over_masks() {
        let s =
            BuiltinSettings { pii: Some((vec![], Action::Mask)), secrets: Some(Action::Block), ..Default::default() };
        let verdict = check(&s, &ask(&["mail a@b.io", "key AKIAIOSFODNN7EXAMPLE"], &[]));
        assert_eq!(
            verdict,
            Verdict::Block { reason: Some("it contains what looks like a secret or credential".into()) }
        );
        assert_eq!(check(&s, &ask(&["nothing here"], &[])), Verdict::Allow);
        assert_eq!(
            check(&s, &ask(&["mail a@b.io", "fine"], &[])),
            Verdict::Mask { texts: vec![Some("mail [EMAIL]".into()), None] }
        );
    }

    #[test]
    fn tools_are_allowed_or_denied_by_name() {
        let deny = BuiltinSettings { tools: Some((vec![], vec!["shell".into()])), ..Default::default() };
        assert_eq!(check(&deny, &ask(&["hi"], &["search"])), Verdict::Allow);
        assert_eq!(
            check(&deny, &ask(&["hi"], &["search", "shell"])),
            Verdict::Block { reason: Some("the tool `shell` is not allowed".into()) }
        );
        let allow = BuiltinSettings { tools: Some((vec!["search".into()], vec![])), ..Default::default() };
        assert!(matches!(check(&allow, &ask(&["hi"], &["browse"])), Verdict::Block { .. }));
        assert_eq!(check(&allow, &ask(&["hi"], &["search"])), Verdict::Allow);
    }

    #[test]
    fn checking_a_long_text_takes_microseconds() {
        let s = BuiltinSettings {
            pii: Some((vec![], Action::Mask)),
            secrets: Some(Action::Mask),
            keywords: Some((vec!["acme".into(), "project x".into()], false, Action::Mask)),
            ..Default::default()
        };
        let text = "Please summarise this ticket about the billing page and the invoice totals. ".repeat(200);
        let request = ask(&[&text], &[]);
        let started = std::time::Instant::now();
        for _ in 0..20 {
            let _ = check(&s, &request);
        }
        let each = started.elapsed() / 20;
        // About 15 KB of text: generous bound so this holds on slow machines and debug builds.
        assert!(each < std::time::Duration::from_millis(20), "{each:?}");
    }
}
