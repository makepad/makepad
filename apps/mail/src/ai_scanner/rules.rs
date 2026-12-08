//! Fast skip rules: a regex on one header that says "this recurring sender
//! never matches". A model proposes them, so every proposal passes nine
//! deterministic gates before it may skip a single message; a rule that is
//! too broad would silently lose mail the person asked for.
use super::{ScanEnvelope, MAX_RULES_PER_MAILBOX, MAX_RULE_PATTERN_BYTES, MAX_SHARED_RULES, RULE_REGEX_MAX_HEAP_BYTES, RULE_REGEX_MAX_SIZE};
use makepad_regex::{ParseOptions, Regex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuleField {
    ListId,
    From,
    Sender,
    ReturnPath,
    Subject,
    Snippet,
    AnyHeader,
}

impl RuleField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ListId => "list_id",
            Self::From => "from",
            Self::Sender => "sender",
            Self::ReturnPath => "return_path",
            Self::Subject => "subject",
            Self::Snippet => "snippet",
            Self::AnyHeader => "any_header",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "list_id" => Self::ListId,
            "from" => Self::From,
            "sender" => Self::Sender,
            "return_path" => Self::ReturnPath,
            "subject" => Self::Subject,
            "snippet" => Self::Snippet,
            "any_header" => Self::AnyHeader,
            _ => return None,
        })
    }
    /// Whether the field holds addresses, so that a provider's whole domain must not match.
    fn holds_addresses(self) -> bool {
        matches!(self, Self::From | Self::Sender | Self::ReturnPath | Self::AnyHeader)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuleScope {
    Mailbox,
    SharedList,
}

impl RuleScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mailbox => "mailbox",
            Self::SharedList => "shared_list",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "mailbox" => Some(Self::Mailbox),
            "shared_list" => Some(Self::SharedList),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleOrigin {
    Ai,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleState {
    Enabled,
    Disabled,
    /// The person deleted this AI rule; the AI cannot add the pattern again.
    Dismissed,
}

impl RuleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Dismissed => "dismissed",
        }
    }
    pub fn from_str_lossy(text: &str) -> Self {
        match text {
            "enabled" => Self::Enabled,
            "dismissed" => Self::Dismissed,
            _ => Self::Disabled,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSample {
    pub from: String,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastRule {
    pub id: String,
    pub scope: RuleScope,
    /// Empty for a shared rule.
    pub mailbox_id: String,
    pub field: RuleField,
    pub pattern: String,
    pub reason: String,
    pub origin: RuleOrigin,
    pub state: RuleState,
    pub skipped_count: u64,
    pub samples: Vec<RuleSample>,
    pub created_at_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposedRule {
    pub field: RuleField,
    pub pattern: String,
    pub reason: String,
    pub scope: RuleScope,
    pub triggered_by_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleRejectReason {
    EmptyOrTooLong,
    ControlCharacters,
    CompileError(String),
    ExceedsHeapBudget,
    MatchesEmptyString,
    MatchesCanaryCorpus(&'static str),
    InsufficientLiteralSpecificity,
    MatchesPublicEmailProvider(&'static str),
    TriggerMismatch,
    ContradictsPositiveMatch { msg_key: String },
    DuplicateOrDismissed,
    RuleLimitReached,
}

impl std::fmt::Display for RuleRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOrTooLong => write!(f, "the pattern must be 3 to {MAX_RULE_PATTERN_BYTES} bytes"),
            Self::ControlCharacters => f.write_str("the pattern has control characters"),
            Self::CompileError(error) => write!(f, "the pattern does not compile: {error}"),
            Self::ExceedsHeapBudget => f.write_str("the pattern is too large"),
            Self::MatchesEmptyString => f.write_str("the pattern matches empty text, so it would skip everything"),
            Self::MatchesCanaryCorpus(canary) => write!(f, "the pattern is too broad: it matches ordinary mail like {canary:?}"),
            Self::InsufficientLiteralSpecificity => f.write_str("the pattern needs at least 4 literal characters in a row"),
            Self::MatchesPublicEmailProvider(address) => write!(f, "the pattern would skip personal mail such as {address}"),
            Self::TriggerMismatch => f.write_str("the pattern does not match the non-matching email it was proposed for"),
            Self::ContradictsPositiveMatch { msg_key } => write!(f, "the pattern matches message {msg_key}, which did match"),
            Self::DuplicateOrDismissed => f.write_str("this rule exists already, or was removed by the person"),
            Self::RuleLimitReached => f.write_str("the rule list is full"),
        }
    }
}

/// Ordinary mail and billing mail no skip rule may match.
const CANARIES: [&str; 12] = [
    "a",
    "12345",
    "hello world",
    "Invoice #1042 from Acme Corp",
    "Receipt for your order #8821",
    "Your monthly statement is ready",
    "Payment confirmation - $49.00",
    "Tax invoice attached (PDF)",
    "Re: Meeting tomorrow",
    "alice@company.example",
    "billing@stripe.com",
    "accounting@vendor-co.com",
];

/// A personal address at each common provider.
const PROVIDER_PROBES: [&str; 10] = [
    "person7391@gmail.com",
    "person7391@outlook.com",
    "person7391@hotmail.com",
    "person7391@yahoo.com",
    "person7391@icloud.com",
    "person7391@proton.me",
    "person7391@protonmail.com",
    "person7391@me.com",
    "person7391@live.com",
    "person7391@fastmail.com",
];

const MIN_LITERAL_RUN: usize = 4;

/// Gates 1 to 3: the pattern without a leading `(?i)`, of a sane length,
/// compiled within tight size limits, and matching no empty text. The regex
/// is `!Send`: compile it on the thread that evaluates it.
pub fn compile_rule_regex(raw_pattern: &str) -> Result<(String, Regex), RuleRejectReason> {
    let pattern = raw_pattern.trim();
    let pattern = pattern.strip_prefix("(?i)").unwrap_or(pattern);
    if pattern.len() < 3 || pattern.len() > MAX_RULE_PATTERN_BYTES {
        return Err(RuleRejectReason::EmptyOrTooLong);
    }
    if pattern.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(RuleRejectReason::ControlCharacters);
    }
    let options = ParseOptions { ignore_case: true, multiline: false, dot_all: false, ascii_word_boundary: true, max_size: RULE_REGEX_MAX_SIZE };
    let regex = Regex::new_with_options(pattern, options).map_err(|error| RuleRejectReason::CompileError(format!("{error:?}")))?;
    if regex.heap_bytes() > RULE_REGEX_MAX_HEAP_BYTES {
        return Err(RuleRejectReason::ExceedsHeapBudget);
    }
    if regex.run("", &mut []) {
        return Err(RuleRejectReason::MatchesEmptyString);
    }
    Ok((pattern.to_owned(), regex))
}

/// The longest run of literal characters every match must contain: the
/// shortest such run over the top-level alternatives. An escaped
/// punctuation mark counts as one literal; classes, wildcards, groups and
/// quantified characters end a run.
fn longest_literal_run(pattern: &str) -> usize {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut best, mut run, mut depth) = (0usize, 0usize, 0usize);
    let mut shortest: Option<usize> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut literal = false;
        match c {
            '\\' => {
                i += 1;
                literal = chars.get(i).is_some_and(|next| !next.is_ascii_alphanumeric());
            }
            '[' => {
                // A class ends at the first `]` that is not its first member or escaped.
                i += 1;
                if chars.get(i) == Some(&'^') {
                    i += 1;
                }
                if chars.get(i) == Some(&']') {
                    i += 1;
                }
                while i < chars.len() && chars[i] != ']' {
                    if chars[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            '{' => {
                while i < chars.len() && chars[i] != '}' {
                    i += 1;
                }
            }
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                best = best.max(run);
                shortest = Some(shortest.map_or(best, |least| least.min(best)));
                best = 0;
                run = 0;
                i += 1;
                continue;
            }
            '.' | '*' | '+' | '?' | '^' | '$' | '|' => {}
            _ => literal = true,
        }
        match (literal, chars.get(i + 1)) {
            // A character that may be absent is no fixed literal.
            (true, Some('*' | '?' | '{')) | (false, _) => {
                best = best.max(run);
                run = 0;
            }
            // One that repeats ends a run and starts the next.
            (true, Some('+')) => {
                best = best.max(run + 1);
                run = 1;
                i += 1;
            }
            (true, _) => run += 1,
        }
        i += 1;
    }
    best = best.max(run);
    shortest.map_or(best, |least| least.min(best))
}

/// The text of `field` in `env`.
pub fn field_text(env: &ScanEnvelope, field: RuleField) -> std::borrow::Cow<'_, str> {
    let h = &env.list_headers;
    match field {
        RuleField::ListId => h.list_id.as_str().into(),
        RuleField::From => env.from.as_str().into(),
        RuleField::Sender => h.sender.as_str().into(),
        RuleField::ReturnPath => h.return_path.as_str().into(),
        RuleField::Subject => env.subject.as_str().into(),
        RuleField::Snippet => env.snippet.as_str().into(),
        RuleField::AnyHeader => [
            env.from.as_str(),
            env.to.as_str(),
            &h.reply_to,
            &h.sender,
            &h.return_path,
            &h.list_id,
            &h.list_unsubscribe,
            &h.precedence,
            &h.auto_submitted,
            &env.subject,
        ]
        .join("\n")
        .into(),
    }
}

fn rule_matches(regex: &Regex, field: RuleField, env: &ScanEnvelope) -> bool {
    let text = field_text(env, field);
    !text.is_empty() && regex.run(text.as_ref(), &mut [])
}

/// Gates 4 to 6, which need no mailbox state.
fn check_breadth(pattern: &str, field: RuleField, regex: &Regex) -> Result<(), RuleRejectReason> {
    if let Some(canary) = CANARIES.iter().find(|canary| regex.run(**canary, &mut [])) {
        return Err(RuleRejectReason::MatchesCanaryCorpus(canary));
    }
    if field.holds_addresses() {
        if let Some(address) = PROVIDER_PROBES.iter().find(|address| regex.run(**address, &mut [])) {
            return Err(RuleRejectReason::MatchesPublicEmailProvider(address));
        }
    }
    if longest_literal_run(pattern) < MIN_LITERAL_RUN {
        return Err(RuleRejectReason::InsufficientLiteralSpecificity);
    }
    Ok(())
}

fn check_duplicates_and_caps(pattern: &str, field: RuleField, scope: RuleScope, existing_rules: &[FastRule]) -> Result<(), RuleRejectReason> {
    // Any state counts: a rule the person disabled or removed stays theirs.
    if existing_rules.iter().any(|rule| rule.scope == scope && rule.field == field && rule.pattern.eq_ignore_ascii_case(pattern)) {
        return Err(RuleRejectReason::DuplicateOrDismissed);
    }
    let active = existing_rules.iter().filter(|rule| rule.scope == scope && rule.state == RuleState::Enabled).count();
    let cap = if scope == RuleScope::Mailbox { MAX_RULES_PER_MAILBOX } else { MAX_SHARED_RULES };
    if active >= cap {
        return Err(RuleRejectReason::RuleLimitReached);
    }
    Ok(())
}

/// Gates 1 to 7, which need nothing the store keeps: the pattern compiles,
/// is narrow enough, and matches the message it was proposed for, which
/// the model called no match.
pub fn check_proposal_alone(proposal: &ProposedRule, trigger_env: &ScanEnvelope, trigger_was_no_match: bool) -> Result<(String, Regex), RuleRejectReason> {
    let (pattern, regex) = compile_rule_regex(&proposal.pattern)?;
    check_breadth(&pattern, proposal.field, &regex)?;
    if !trigger_was_no_match || !rule_matches(&regex, proposal.field, trigger_env) {
        return Err(RuleRejectReason::TriggerMismatch);
    }
    Ok((pattern, regex))
}

/// All nine gates, in order, for a rule a model proposed. `existing_rules`
/// are the rules that apply to the mailbox (its own and the shared ones, in
/// any state); `positive_matches` are the messages the scan kept. A shared
/// rule proposed for mail without list headers becomes a mailbox rule.
pub fn validate_ai_proposal(
    proposal: &ProposedRule,
    trigger_env: &ScanEnvelope,
    trigger_was_no_match: bool,
    existing_rules: &[FastRule],
    positive_matches: &[ScanEnvelope],
) -> Result<(String, RuleScope, Regex), RuleRejectReason> {
    let (pattern, regex) = check_proposal_alone(proposal, trigger_env, trigger_was_no_match)?;
    let scope = if proposal.scope == RuleScope::SharedList && !trigger_env.has_mailing_list_evidence() { RuleScope::Mailbox } else { proposal.scope };
    if let Some(positive) = positive_matches.iter().find(|env| rule_matches(&regex, proposal.field, env)) {
        return Err(RuleRejectReason::ContradictsPositiveMatch { msg_key: positive.msg_key.clone() });
    }
    check_duplicates_and_caps(&pattern, proposal.field, scope, existing_rules)?;
    Ok((pattern, scope, regex))
}

/// A rule the person wrote: it must compile, match no empty text, and be new.
pub fn validate_manual_rule(field: RuleField, raw_pattern: &str, existing_rules: &[FastRule]) -> Result<(String, Regex), RuleRejectReason> {
    let (pattern, regex) = compile_rule_regex(raw_pattern)?;
    if existing_rules.iter().any(|rule| rule.field == field && rule.pattern.eq_ignore_ascii_case(&pattern) && rule.state != RuleState::Dismissed) {
        return Err(RuleRejectReason::DuplicateOrDismissed);
    }
    Ok((pattern, regex))
}

/// The enabled rules, compiled on the thread that runs Stage 0.
#[derive(Default)]
pub struct CompiledRuleSet {
    entries: Vec<(String, RuleField, Regex)>,
}

impl CompiledRuleSet {
    /// `rules` are those that apply to one mailbox. A stored rule that no
    /// longer compiles is left out.
    pub fn compile_enabled(rules: &[FastRule]) -> Self {
        let entries = rules
            .iter()
            .filter(|rule| rule.state == RuleState::Enabled)
            .filter_map(|rule| compile_rule_regex(&rule.pattern).ok().map(|(_, regex)| (rule.id.clone(), rule.field, regex)))
            .collect();
        Self { entries }
    }
    pub fn push(&mut self, rule_id: String, field: RuleField, regex: Regex) {
        self.entries.push((rule_id, field, regex));
    }
    pub fn remove(&mut self, rule_id: &str) {
        self.entries.retain(|(id, ..)| id != rule_id);
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// The first enabled rule that skips `env`.
    pub fn first_match(&self, env: &ScanEnvelope) -> Option<&str> {
        self.entries.iter().find(|(_, field, regex)| rule_matches(regex, *field, env)).map(|(id, ..)| id.as_str())
    }
    /// Whether rule `rule_id` skips `env`.
    pub fn rule_matches(&self, rule_id: &str, env: &ScanEnvelope) -> bool {
        self.entries.iter().any(|(id, field, regex)| id == rule_id && rule_matches(regex, *field, env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn newsletter() -> ScanEnvelope {
        let mut env = ScanEnvelope { msg_key: "n1".into(), from: "Rust Weekly <digest@news.rust-weekly.example>".into(), subject: "This week in Rust 512".into(), ..Default::default() };
        env.list_headers.list_id = "<RUST-USERS.lists.rust-lang.org>".into();
        env
    }
    fn proposal(field: RuleField, pattern: &str, scope: RuleScope) -> ProposedRule {
        ProposedRule { field, pattern: pattern.into(), reason: "newsletter".into(), scope, triggered_by_id: "n1".into() }
    }
    fn rule(id: &str, pattern: &str, state: RuleState) -> FastRule {
        FastRule {
            id: id.into(),
            scope: RuleScope::Mailbox,
            mailbox_id: "mb-1".into(),
            field: RuleField::ListId,
            pattern: pattern.into(),
            reason: String::new(),
            origin: RuleOrigin::Ai,
            state,
            skipped_count: 0,
            samples: Vec::new(),
            created_at_unix: 0,
        }
    }

    #[test]
    fn all_nine_guardrails_block_overbroad_and_accept_specific() {
        let env = newsletter();
        let check = |field, pattern: &str, scope| validate_ai_proposal(&proposal(field, pattern, scope), &env, true, &[], &[]).map(|(pattern, scope, _)| (pattern, scope));

        // Gates 1-3: length, control characters, compile limits, empty match.
        assert_eq!(check(RuleField::ListId, "ab", RuleScope::Mailbox), Err(RuleRejectReason::EmptyOrTooLong));
        assert_eq!(check(RuleField::ListId, &"a".repeat(257), RuleScope::Mailbox), Err(RuleRejectReason::EmptyOrTooLong));
        assert_eq!(check(RuleField::ListId, "rust\u{7}users", RuleScope::Mailbox), Err(RuleRejectReason::ControlCharacters));
        for unsupported in ["(?=rust)users", "rust(users", "a{10000}{10000}"] {
            assert!(matches!(check(RuleField::ListId, unsupported, RuleScope::Mailbox), Err(RuleRejectReason::CompileError(_) | RuleRejectReason::ExceedsHeapBudget)), "{unsupported}");
        }
        assert_eq!(check(RuleField::ListId, ".*", RuleScope::Mailbox), Err(RuleRejectReason::EmptyOrTooLong));
        assert!(check(RuleField::ListId, "rust|", RuleScope::Mailbox).is_err(), "an empty alternative");
        for empty in ["(.*)", ".*.*", "^$|x", "a*b*", "(?:rust)?"] {
            assert_eq!(check(RuleField::ListId, empty, RuleScope::Mailbox), Err(RuleRejectReason::MatchesEmptyString), "{empty}");
        }
        // Gate 4: every canary of ordinary and billing mail stays unmatched.
        for (broad, canary) in [("(.+)", "a"), ("invoice", "Invoice #1042 from Acme Corp"), ("billing@", "billing@stripe.com"), (r"[a-z]+@[a-z]+", "alice@company.example"), ("statement", "Your monthly statement is ready")] {
            assert_eq!(check(RuleField::Subject, broad, RuleScope::Mailbox), Err(RuleRejectReason::MatchesCanaryCorpus(canary)), "{broad}");
        }
        // A Unicode word class is larger than a rule may be: refused before it can match anything.
        assert!(matches!(check(RuleField::From, r"\w+@\w+", RuleScope::Mailbox), Err(RuleRejectReason::CompileError(_))));
        for canary in CANARIES {
            let literal: String = canary.chars().flat_map(|c| if ".$()".contains(c) { vec!['\\', c] } else { vec![c] }).collect();
            assert!(matches!(check(RuleField::Subject, &literal, RuleScope::Mailbox), Err(RuleRejectReason::EmptyOrTooLong | RuleRejectReason::MatchesCanaryCorpus(_))), "{canary}");
        }
        // Gate 5: a whole mail provider is never skipped; one address there may be.
        for provider in [r"@gmail\.com", r"gmail\.com$", r".*@outlook\.com", r"@proton\.me"] {
            assert!(matches!(check(RuleField::From, provider, RuleScope::Mailbox), Err(RuleRejectReason::MatchesPublicEmailProvider(_))), "{provider}");
        }
        let mut gmail_digest = newsletter();
        gmail_digest.from = "weekly-digest@gmail.com".into();
        assert!(validate_ai_proposal(&proposal(RuleField::From, r"weekly-digest@gmail\.com", RuleScope::Mailbox), &gmail_digest, true, &[], &[]).is_ok());
        // Gate 6: four literal characters in a row, in every alternative.
        for vague in ["[0-9]{7,}", "[a-z0-9._-]+[0-9]{6}", r"rust-users\.lists|[0-9]{9}", "r.u.s.t.-.u.s.e.r.s"] {
            assert_eq!(check(RuleField::ListId, vague, RuleScope::Mailbox), Err(RuleRejectReason::InsufficientLiteralSpecificity), "{vague}");
        }
        assert_eq!(longest_literal_run(r"rust-users\.lists\.rust-lang\.org"), 30);
        assert_eq!(longest_literal_run(r"ab[cdef]gh+ijk?l"), 3);

        // Gate 7: the rule must match the non-matching email it came from.
        assert_eq!(check(RuleField::ListId, r"go-nuts\.googlegroups\.com", RuleScope::Mailbox), Err(RuleRejectReason::TriggerMismatch));
        let specific = proposal(RuleField::ListId, r"(?i)rust-users\.lists\.rust-lang\.org", RuleScope::SharedList);
        assert_eq!(validate_ai_proposal(&specific, &env, false, &[], &[]).err(), Some(RuleRejectReason::TriggerMismatch), "never from a match");
        // Accepted: the inline flag is dropped, matching ignores case, and list mail keeps the shared scope.
        let (pattern, scope, regex) = validate_ai_proposal(&specific, &env, true, &[], &[]).unwrap();
        assert_eq!((pattern.as_str(), scope), (r"rust-users\.lists\.rust-lang\.org", RuleScope::SharedList));
        assert!(regex.run("<rust-users.lists.rust-lang.org>", &mut []) && !regex.run("<rust-dev.lists.rust-lang.org>", &mut []));
        // Without list headers a shared rule becomes a mailbox rule.
        let mut bot = ScanEnvelope { msg_key: "b1".into(), from: "CI <builds@ci.vendor.example>".into(), ..Default::default() };
        let from_rule = proposal(RuleField::From, r"builds@ci\.vendor\.example", RuleScope::SharedList);
        assert_eq!(validate_ai_proposal(&from_rule, &bot, true, &[], &[]).map(|(_, scope, _)| scope), Ok(RuleScope::Mailbox));
        bot.list_headers.precedence = "bulk".into();
        assert_eq!(validate_ai_proposal(&from_rule, &bot, true, &[], &[]).map(|(_, scope, _)| scope), Ok(RuleScope::SharedList));

        // Gate 8: no rule may match mail the scan kept.
        let mut invoice = newsletter();
        invoice.msg_key = "inv-7".into();
        assert_eq!(
            validate_ai_proposal(&specific, &env, true, &[], std::slice::from_ref(&invoice)).err(),
            Some(RuleRejectReason::ContradictsPositiveMatch { msg_key: "inv-7".into() })
        );
        // Gate 9: a dismissed or disabled rule is not added again, and the list has a cap.
        let mailbox_rule = proposal(RuleField::ListId, r"rust-users\.lists\.rust-lang\.org", RuleScope::Mailbox);
        for state in [RuleState::Dismissed, RuleState::Disabled, RuleState::Enabled] {
            let existing = [rule("rule-1", r"RUST-users\.lists\.rust-lang\.org", state)];
            assert_eq!(validate_ai_proposal(&mailbox_rule, &env, true, &existing, &[]).err(), Some(RuleRejectReason::DuplicateOrDismissed), "{state:?}");
        }
        let full: Vec<FastRule> = (0..MAX_RULES_PER_MAILBOX).map(|i| rule(&format!("rule-{i}"), &format!(r"list-{i}\.example\.org"), RuleState::Enabled)).collect();
        assert_eq!(validate_ai_proposal(&mailbox_rule, &env, true, &full, &[]).err(), Some(RuleRejectReason::RuleLimitReached));
        assert!(validate_ai_proposal(&mailbox_rule, &env, true, &full[1..], &[]).is_ok(), "255 enabled rules leave room for one");

        // Stage 0 uses the first enabled rule that matches; a disabled one is not compiled.
        let mut set = CompiledRuleSet::compile_enabled(&[rule("off", r"rust-users\.lists", RuleState::Disabled), rule("on", r"rust-users\.lists\.rust-lang\.org", RuleState::Enabled)]);
        assert_eq!((set.len(), set.first_match(&env)), (1, Some("on")));
        assert!(set.first_match(&bot).is_none() && set.rule_matches("on", &env));
        set.remove("on");
        assert!(set.is_empty() && set.first_match(&env).is_none());
        // A person's own rule skips the breadth gates but not the compile ones.
        assert!(validate_manual_rule(RuleField::Subject, "statement", &[]).is_ok());
        assert_eq!(validate_manual_rule(RuleField::Subject, "(.*)", &[]).err(), Some(RuleRejectReason::MatchesEmptyString));
    }
}
