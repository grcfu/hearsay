//! AI titles and summaries.
//!
//! This is the only code in Hearsay that sends anything off the machine, and it runs
//! only when the user asks for a summary with their own key. Recording, transcription,
//! search and playback never call it — a missing key degrades the app to transcripts,
//! it does not block anything.
//!
//! Summaries are derived data. They are generated from stored segments and can be
//! regenerated at any time without re-transcribing, which is why the transcript, not the
//! summary, is the source of truth.
//!
//! Rust has no official Anthropic SDK, so this speaks the Messages API over HTTP
//! directly.

use crate::db::Segment;
use crate::secrets;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const API_URL: &str = "https://api.anthropic.com/v1/messages";
pub(crate) const API_VERSION: &str = "2023-06-01";

/// Server-side fallback: if a safety classifier declines the request, the API retries it
/// on another model within the same call rather than handing back a refusal. A meeting
/// transcript can mention almost anything, so a false positive should not cost the user
/// their summary.
pub(crate) const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// The model used for summaries when Anthropic is the provider.
pub const DEFAULT_MODEL: &str = "claude-opus-5";

pub(crate) const GEMINI_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Gemini models to try for a summary, in order, stopping at the first that answers.
///
/// A list rather than one name, because the two ways of naming a single model both fail
/// and they fail in opposite directions:
///
/// - **A pinned version rots.** `gemini-2.5-flash` was pinned here and stopped being
///   available to new keys within weeks. Google retires numbered models faster than a
///   local-first app gets rebuilt.
/// - **An alias rides whatever Google shipped last week.** `gemini-flash-latest` was the
///   fix for the above, and it is hot-swapped to the newest Flash release — *including a
///   preview or experimental one*. A newly released model is capacity-starved for its
///   first weeks, and the API sheds that load as 503 "this model is currently
///   experiencing high demand". That is server-side and Google-wide: it is not the key,
///   not the request, and not something a paid tier or a longer backoff fixes.
///
/// So neither is trusted alone. A mature stable release is tried first — summarising is
/// not a frontier task, and §8a already picks Flash over Pro for the same reason — and
/// the alias sits at the end as the backstop that cannot rot. Whichever answers is
/// recorded in `events.model_used`, so what produced a summary is never a guess.
///
/// Checked against the API on 22 September 2026, one candidate at a time, because a
/// summary that fails reports only the last model's error and every earlier failure is
/// invisible from the outside:
///
/// | Candidate | Result |
/// |---|---|
/// | `gemini-3.5-flash` | no response inside 45s |
/// | `gemini-3.6-flash` | answered, 1.4s |
/// | `gemini-2.5-flash` | 404, "no longer available to new users... use `gemini-3.6-flash`" |
/// | `gemini-flash-latest` | answered, 5.0s |
/// | `gemini-3.7-flash` | answered, 4.2s |
/// | `gemini-3.8-flash` | 503, high demand — general availability three weeks earlier |
///
/// Two of the four in the list had stopped being worth an attempt, and the first of them
/// hung rather than refusing, so every summary paid a timeout before anything else was
/// tried. `gemini-3.8-flash` is left out deliberately: it is the newest release and the
/// bullet above is exactly about it, so listing it would spend three attempts on a 503
/// and then three more on the alias, which resolves to it.
///
/// Checked again on 13 October 2026, on an hour-long fabricated transcript, after every
/// summary for eleven days had failed:
///
/// | Candidate | Result |
/// |---|---|
/// | `gemini-3.6-flash` | answered in 2–5s, until its free-tier allowance of 20 a day ran out |
/// | `gemini-3.7-flash` | 503, high demand, on every attempt |
/// | `gemini-flash-latest` | 503 on every attempt, then 429 on its own daily quota |
/// | `gemini-3.5-flash` | answered, but its quota is `gemini-3.6-flash`'s, so it adds nothing |
/// | `gemini-3.5-flash-lite` | answered in under 2s on every attempt, on a quota of its own |
///
/// With the two after it both out of capacity, the list had one working model, and on a
/// free-tier key that is twenty summaries and questions a day. `gemini-3.5-flash-lite` goes
/// in ahead of the alias: a smaller model, but summarising is reorganising text under a
/// fixed schema, and on a free-tier key its separate allowance is what keeps a summary
/// arriving once the Flash quota is spent.
pub const GEMINI_MODELS: &[&'static str] = &[
    "gemini-3.6-flash",
    "gemini-3.7-flash",
    // A separate daily quota from the Flash models above, and the one still answering
    // when they are all busy or spent.
    "gemini-3.5-flash-lite",
    // Last, deliberately: if every name above has been retired, this is still something.
    "gemini-flash-latest",
];

/// The first candidate, for anything that needs a single name to show.
pub const DEFAULT_GEMINI_MODEL: &str = GEMINI_MODELS[0];

/// Generous, because thinking tokens count against this ceiling and a truncated summary
/// is worse than a slow one.
const MAX_TOKENS: u32 = 16_000;

/// Summaries of an hour-long meeting take a while. Well above the default so a long
/// transcript does not fail on a client-side timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// How many times a request is sent before a busy provider is reported as a failure.
///
/// Three, not more: past that the user is waiting long enough that being told to try
/// again themselves is more honest than a spinner that keeps its reasons to itself.
const SEND_ATTEMPTS: u32 = 3;

/// How long to wait before the second attempt when the provider does not say. Doubled
/// for each one after it.
///
/// Five, not the two it was: a capacity spike at either provider routinely outlasts the
/// six seconds three attempts used to span, and giving up inside it reports an outage
/// that has already passed. Where the provider names its own delay that is used instead
/// — see `Busy::retry_after`.
const RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// The longest wait a provider can ask for and be obeyed.
///
/// A provider under load sometimes names a delay in minutes. Honouring that would leave
/// the user in front of a spinner with no way to tell it apart from a hang, and §8a's
/// three attempts are meant to be a blip absorbed rather than a queue joined. Past this
/// the wait is capped and, if the provider is still busy, reported.
const MAX_ASKED_WAIT: Duration = Duration::from_secs(30);

/// How much thinking to ask a Gemini model for.
///
/// Gemini 3.x Flash defaults to *medium*, and on a transcript of any length that is the
/// difference between a summary arriving in seconds and one that does not arrive inside
/// the five-minute request timeout at all — with the thought tokens charged to the user's
/// key either way.
///
/// Low rather than medium for the reason §8a already picks Flash over Pro: this is
/// summarising, not reasoning. The model is being asked to reorganise text it has been
/// handed, under a schema that already fixes the shape of the answer, and told explicitly
/// not to infer anything the transcript does not say. Not `minimal`, because the action
/// items do need the model to work out who committed to what.
pub(crate) const THINKING_LEVEL: &str = "low";

/// The same intent in the dialect Gemini 2.5 speaks: a ceiling on thought tokens rather
/// than a named level. Small, not zero — zero disables thinking outright, and the action
/// items are the one part of this that benefits from some.
pub(crate) const THINKING_BUDGET: u32 = 1024;

/// The number of ways of asking, including asking for nothing.
pub(crate) const THINKING_DIALECTS: usize = 3;

/// How thinking is requested, by dialect, newest first.
///
/// **The field is nested inside `thinkingConfig`, not set beside `maxOutputTokens`.** Put
/// flat in `generationConfig` it is rejected as an unknown name, and because that reads as
/// the hint being refused, the request is quietly sent again without it — the model then
/// runs at its default *medium* and the whole point of the hint is lost with nothing on
/// screen to say so. That is exactly the failure this comment exists to prevent
/// recurring.
///
/// `thinkingLevel` arrived with Gemini 3.x; before it the same intent was `thinkingBudget`.
/// The API rejects the wrong one with a 400 naming the field, and refuses both at once, so
/// they are tried in turn rather than the intent being abandoned at the first refusal.
/// Only a model that will not take either is sent a request with no hint.
pub(crate) fn thinking_config(dialect: usize) -> Option<serde_json::Value> {
    match dialect {
        0 => Some(serde_json::json!({ "thinkingLevel": THINKING_LEVEL })),
        1 => Some(serde_json::json!({ "thinkingBudget": THINKING_BUDGET })),
        _ => None,
    }
}

/// A model that would not accept the thinking hint it was given.
///
/// Its own kind of error because it says nothing about the transcript — only about the
/// dialect the request was written in — so the next dialect is worth trying. Matched on
/// the field name, so a genuine `INVALID_ARGUMENT` is still reported.
#[derive(Debug, thiserror::Error)]
#[error("the model would not take that thinking hint: {message}")]
pub(crate) struct ThinkingRejected {
    pub message: String,
}

/// Whether a rejection is the model refusing the thinking hint rather than the request.
pub(crate) fn rejected_the_thinking_hint(status: u16, message: &str) -> bool {
    status == 400 && message.to_ascii_lowercase().contains("thinking")
}

/// Sends the request in each thinking dialect in turn, stopping at the first accepted.
///
/// Not folded into `with_retry`: that exists for a provider which never looked at the
/// request, and this is a provider that looked and objected to one field. Sending the
/// identical request again would collect the identical objection.
pub(crate) fn across_thinking_dialects<T>(
    mut attempt: impl FnMut(Option<&serde_json::Value>) -> Result<T>,
) -> Result<T> {
    let mut last: Option<anyhow::Error> = None;

    for dialect in 0..THINKING_DIALECTS {
        let hint = thinking_config(dialect);
        match attempt(hint.as_ref()) {
            Err(error) if error.downcast_ref::<ThinkingRejected>().is_some() => {
                tracing::warn!("thinking dialect {dialect} refused, trying the next: {error:#}");
                last = Some(error);
            }
            outcome => return outcome,
        }
    }

    Err(last.unwrap_or_else(|| anyhow!("no thinking dialect was tried")))
}

/// A provider that was too busy to look at the request.
///
/// Its own kind of error because it is the only kind worth sending again: it says
/// nothing about the request, so the same one is likely to succeed a moment later. A
/// rejected request — a bad key, a retired model, a transcript too long — will be
/// rejected identically however many times it is sent.
#[derive(Debug, thiserror::Error)]
#[error("{provider} is too busy to answer right now ({status}): {message}")]
pub struct Busy {
    pub provider: &'static str,
    pub status: u16,
    pub message: String,
    /// How long the provider asked to be left alone, when it said.
    ///
    /// Both providers will name a delay — Anthropic in a `retry-after` header, Gemini in
    /// a `RetryInfo` inside the error body — and it is the only party that knows how long
    /// its own spike will last. Discarding it and waiting a fixed two seconds instead is
    /// what had Hearsay give up after six seconds on an outage the provider had said to
    /// come back to in twenty.
    pub retry_after: Option<Duration>,
}

/// The delay a provider named in a `retry-after` header: `retry-after: 25`.
///
/// The HTTP-date form is deliberately not read: it is dated by the provider's clock, and
/// a skewed one here would turn a short wait into a long one or none at all. Where
/// neither this nor `asked_wait_body` finds a figure the doubling wait applies — a
/// missing hint is not an error, it just means the provider did not say.
pub(crate) fn asked_wait_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds: f64 = headers.get("retry-after")?.to_str().ok()?.trim().parse().ok()?;
    duration_from_seconds(seconds)
}

/// The delay a provider named in the error body. Google returns its as `error.details[]
/// = { @type: ...RetryInfo, retryDelay: "25s" }` rather than as a header.
pub(crate) fn asked_wait_body(body: &serde_json::Value) -> Option<Duration> {
    let details = body.get("error")?.get("details")?.as_array()?;
    for detail in details {
        let kind = detail.get("@type").and_then(serde_json::Value::as_str).unwrap_or("");
        if !kind.ends_with("RetryInfo") {
            continue;
        }
        let delay = detail.get("retryDelay").and_then(serde_json::Value::as_str)?;
        let seconds: f64 = delay.trim_end_matches('s').parse().ok()?;
        return duration_from_seconds(seconds);
    }
    None
}

/// A wait only counts if it is positive and finite: a provider asking for zero or for
/// something nonsensical is telling us nothing, and `Duration::from_secs_f64` panics on
/// a negative or a NaN.
fn duration_from_seconds(seconds: f64) -> Option<Duration> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(seconds))
}

/// A model this key cannot reach: retired, renamed, or never offered to it.
///
/// Its own kind of error for the same reason `Busy` is: it says nothing about the
/// request, only about the name it was addressed to, so the next candidate is worth
/// trying. Every other rejection is a verdict on what was sent and stops the attempt.
#[derive(Debug, thiserror::Error)]
#[error("{provider} does not offer the model {model} to this key: {message}")]
pub struct ModelGone {
    pub provider: &'static str,
    pub model: String,
    pub message: String,
}

/// A model whose daily allowance on this key is used up.
///
/// Gemini's free tier gives each model its own count of requests per day, and once it is
/// spent the API answers 429 with a `RetryInfo` measured in hours. That status is shared
/// with a per-minute rate limit, which *is* worth waiting out, and read as one the walk
/// waited thirty seconds three times over on a model that would not answer until the next
/// day, then told the user the provider was busy and to try again in a minute.
///
/// Its own kind of error because it is neither of the two it was being read as. It is not
/// a blip — sending the same request again collects the same refusal until the quota
/// resets — and it is not a verdict on the request either: the count is per model, so the
/// next candidate has an allowance of its own.
#[derive(Debug, thiserror::Error)]
#[error("{provider}'s daily quota for {model} on this key is used up{}", resets_in_words(*.resets_in))]
pub struct QuotaSpent {
    pub provider: &'static str,
    pub model: String,
    /// How long until the provider says the count resets, when it said.
    pub resets_in: Option<Duration>,
}

/// " — it resets in about 21 hours", or nothing when the provider gave no figure.
fn resets_in_words(resets_in: Option<Duration>) -> String {
    let Some(wait) = resets_in else {
        return String::new();
    };
    let minutes = wait.as_secs().div_ceil(60);
    if minutes < 90 {
        format!(" — it resets in about {minutes} minutes")
    } else {
        format!(" — it resets in about {} hours", (minutes + 30) / 60)
    }
}

/// Whether a Gemini 429 is a spent daily quota rather than a rate limit.
///
/// Read from the `QuotaFailure` detail Google attaches, whose `quotaId` names the window —
/// `GenerateRequestsPerDayPerProjectPerModel-FreeTier` — rather than from the message
/// text, which is prose and changes. A per-minute quota is left to the ordinary busy
/// retry, which is what it is for.
pub(crate) fn gemini_daily_quota_spent(status: u16, body: &serde_json::Value) -> bool {
    if status != 429 {
        return false;
    }
    let Some(details) = body
        .get("error")
        .and_then(|error| error.get("details"))
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    details
        .iter()
        .filter(|detail| {
            detail
                .get("@type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind.ends_with("QuotaFailure"))
        })
        .filter_map(|detail| detail.get("violations").and_then(serde_json::Value::as_array))
        .flatten()
        .filter_map(|violation| violation.get("quotaId").and_then(serde_json::Value::as_str))
        .any(|id| id.contains("PerDay"))
}

/// Whether an error means another model is worth trying: the provider ran out of
/// capacity for this one, has used up this key's allowance for it, or does not have it
/// at all.
fn worth_another_model(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Busy>().is_some()
        || error.downcast_ref::<QuotaSpent>().is_some()
        || error.downcast_ref::<ModelGone>().is_some()
}

/// What became of one model in a walk that moved past it, in a few words.
fn why_passed_over(error: &anyhow::Error) -> &'static str {
    if error.downcast_ref::<QuotaSpent>().is_some() {
        "daily quota used up"
    } else if error.downcast_ref::<ModelGone>().is_some() {
        "not offered to this key"
    } else {
        "busy"
    }
}

/// Tries each model in turn, moving on when one is out of capacity or gone, and returns
/// the answer along with the name that produced it.
///
/// The retry in `with_retry` is the inner loop — a blip on one model is waited out before
/// the next is considered — because switching model on a one-second wobble would change
/// which model wrote a summary for no reason. Only a model that stays unavailable for all
/// three attempts is given up on.
pub fn across_models<T>(
    models: &[&'static str],
    report: impl FnMut(RetryNotice),
    attempt: impl FnMut(&str) -> Result<T>,
) -> Result<(T, &'static str)> {
    walking(models, RETRY_BACKOFF, report, attempt)
}

/// The walk, with the first wait passed in so tests need not sit through three backoffs
/// per candidate.
fn walking<T>(
    models: &[&'static str],
    first_wait: Duration,
    mut report: impl FnMut(RetryNotice),
    mut attempt: impl FnMut(&str) -> Result<T>,
) -> Result<(T, &'static str)> {
    let mut tried: Vec<String> = Vec::new();
    let mut last: Option<anyhow::Error> = None;

    for model in models {
        match retrying(first_wait, &mut report, || attempt(model)) {
            Ok(value) => return Ok((value, model)),
            Err(error) if worth_another_model(&error) => {
                tracing::warn!("{model} is unavailable, trying the next: {error:#}");
                tried.push(format!("{model} ({})", why_passed_over(&error)));
                last = Some(error);
            }
            // A verdict on the request. Every other model would return it too.
            Err(error) => return Err(error),
        }
    }

    let error = last.unwrap_or_else(|| anyhow!("no model was configured to try"));
    // Name them all, and what each said: told only about the last, this reads as one
    // model being broken rather than as the provider being out of capacity across the
    // board — and a quota spent on the first reads as the provider being busy.
    Err(error.context(format!("tried {}", tried.join(", "))))
}

/// Whether a status means "come back later" rather than "your request was wrong".
///
/// 503 and Anthropic's 529 are the provider out of capacity, 429 is a rate limit, and
/// 500/502/504 are its own faults. None of them are a verdict on what was sent.
pub fn is_transient(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

/// What the caller is told while a busy provider is being waited out.
///
/// A retry is silent from the outside: the button stays spinning and nothing says why.
/// Waiting out the provider's own delay made that silence long enough to look like a
/// hang, so the wait is reported rather than merely logged — the pane can say the
/// provider is busy and when the next attempt goes out.
#[derive(Debug, Clone, Copy)]
pub struct RetryNotice<'a> {
    /// The attempt that just came back busy, counting from one.
    pub attempt: u32,
    /// How many will be made in total.
    pub of: u32,
    /// How long the next one is being held back.
    pub waiting: Duration,
    /// What the provider said.
    pub busy: &'a Busy,
}

/// A reporter for callers with nowhere to put the notice — tests, and anything not
/// driving a user interface.
pub fn ignore_retries(_: RetryNotice) {}

/// Sends a request, trying again while the provider says it is too busy.
///
/// **Only a `Busy` is retried.** A request that timed out or could not connect is not,
/// even though it may well succeed on a second try: the provider may have received and
/// processed the first one, and sending the transcript out again for an answer that may
/// already exist is both a second upload and a second charge on the user's key. A
/// `Busy` carries the provider's own word that it did not get that far.
///
/// This adds no outbound trigger. It is the same explicit press, sent again after the
/// provider declined to handle it.
pub fn with_retry<T>(
    report: impl FnMut(RetryNotice),
    attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    retrying(RETRY_BACKOFF, report, attempt)
}

/// How long to wait before sending again: the provider's own figure where it gave one,
/// capped, and the doubling wait where it did not.
///
/// The provider knows how long its own spike will last and this code does not, so its
/// figure wins over the fallback even when it is the shorter of the two.
fn next_wait(busy: &Busy, fallback: Duration) -> Duration {
    match busy.retry_after {
        Some(asked) => asked.min(MAX_ASKED_WAIT),
        None => fallback,
    }
}

/// The retry loop, with the first wait passed in so tests need not sit through it.
fn retrying<T>(
    first_wait: Duration,
    mut report: impl FnMut(RetryNotice),
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut wait = first_wait;
    let mut sent = 0u32;

    loop {
        sent += 1;
        let error = match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };

        // Anything else is the provider's verdict on the request, and sending it a
        // second time would only collect the same verdict.
        let Some(busy) = error.downcast_ref::<Busy>() else {
            return Err(error);
        };

        if sent >= SEND_ATTEMPTS {
            return Err(error.context(format!(
                "gave up after {sent} attempts. Nothing was saved and the transcript \
                 and audio are untouched — try again in a minute"
            )));
        }

        let this_wait = next_wait(busy, wait);

        tracing::warn!(
            "provider busy on attempt {sent} of {SEND_ATTEMPTS}, waiting {:?}: {error:#}",
            this_wait
        );
        report(RetryNotice {
            attempt: sent,
            of: SEND_ATTEMPTS,
            waiting: this_wait,
            busy,
        });
        std::thread::sleep(this_wait);
        wait *= 2;
    }
}

/// A generated summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    /// A short title the model proposes. Stored as `ai_title`, never overwriting the
    /// user's own title.
    pub title: String,
    /// The summary body, in markdown.
    pub summary_md: String,
    /// Extracted commitments. Rendered into the markdown before storage so the summary
    /// is self-contained.
    #[serde(default)]
    pub action_items: Vec<ActionItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionItem {
    pub text: String,
    /// Who owns it: "you", "them", or "unassigned". The model is told not to guess names.
    #[serde(default)]
    pub owner: String,
}

/// Repairs a body whose line breaks arrived escaped.
///
/// Both providers are asked for JSON against a schema, and a model occasionally writes
/// the escape itself — emitting the two characters `\` and `n` inside the JSON string
/// value. Those survive decoding as those same two characters instead of becoming a line
/// break, and the markdown then renders as one unbroken paragraph: every heading, bullet
/// and blank line is a line-start construct, so all of them vanish at once. Nothing is
/// missing from the summary, but none of its structure is left.
///
/// Only applied when the text holds no real line break at all, which is the signature of
/// a whole body escaped in one go. A body with real newlines is left exactly as the model
/// wrote it: a stray `\n` inside otherwise well-formed markdown is likelier to be
/// something that was said than a mistake to correct, and §8a's rule is that garbled
/// output is reported rather than silently rewritten. This is a decoding repair, not a
/// judgement about content.
fn repair_escaped_newlines(text: &str) -> String {
    if text.contains('\n') || !text.contains("\\n") {
        return text.to_string();
    }
    text.replace("\\r\\n", "\n").replace("\\n", "\n")
}

/// How much of a body has to be loose single letters before it is called shredded.
///
/// Measured over this app's own stored summaries: the clean ones sit at zero, and the
/// one that arrived shredded at 11.5%. Four per cent is well clear of both.
const SHREDDED_SHARE: f64 = 0.04;

/// Below this many words a share means nothing — three fragments in a two-line summary
/// would clear any threshold worth setting.
const SHREDDED_MIN_WORDS: usize = 40;

/// And a floor on the count itself, so a summary that genuinely says "plan B" and names
/// a "J. Smith" cannot be refused for it.
const SHREDDED_MIN_STRAY: usize = 5;

/// Whether the model's prose came back with its words broken into fragments.
///
/// A summary is occasionally returned token-shredded: "the revenue cycle team" arrives as
/// "the re venu e cycl e team", spaces landing on the boundaries the text was tokenised
/// at. It is not a refusal and not a truncation — the response is well-formed JSON that
/// matches the schema, so every check that reads `stop_reason` passes and the body stores
/// and renders as though it were fine.
///
/// It cannot be repaired. Closing the gaps needs a judgement about which were in the text
/// to begin with, and "in-ho use" is indistinguishable from a real hyphenation without
/// guessing — §8a's rule is that garbled output is reported rather than silently
/// rewritten, which is why `repair_escaped_newlines` is a repair and this is not.
///
/// Recognised by the share of one-letter words, which shredding leaves behind in bulk and
/// prose does not: only "a" and "I" are words on their own.
fn looks_shredded(text: &str) -> bool {
    let mut words = 0usize;
    let mut stray = 0usize;

    // Apostrophes are held inside words, so a possessive does not shed an "s" that the
    // count would read as a fragment.
    for word in text.split(|c: char| !c.is_alphabetic() && c != '\'' && c != '\u{2019}') {
        let letters = word.chars().filter(|c| c.is_alphabetic()).count();
        if letters == 0 {
            continue;
        }
        words += 1;
        if letters == 1 && !matches!(word.trim_matches(['\'', '\u{2019}']), "a" | "A" | "I") {
            stray += 1;
        }
    }

    words >= SHREDDED_MIN_WORDS
        && stray >= SHREDDED_MIN_STRAY
        && (stray as f64) / (words as f64) >= SHREDDED_SHARE
}

impl Summary {
    /// Decodes one provider's answer into a summary.
    ///
    /// Both providers are asked for the same JSON against the same schema, so what comes
    /// back is the same shape however differently it was wrapped, and only the two
    /// `summarize_*` functions know how to unwrap it. Everything that judges the decoded
    /// summary belongs here rather than in either of them: a body is no more trustworthy
    /// for having arrived from one provider than the other.
    pub fn parse(text: &str) -> Result<Self> {
        let summary: Self = serde_json::from_str(text)?;

        // Measured over everything the model wrote at once. The fragments are spread
        // across all three fields — the body shredded and the action items with it — and
        // a title or a single item is far too short to judge on its own.
        let prose = std::iter::once(summary.title.as_str())
            .chain(std::iter::once(summary.summary_md.as_str()))
            .chain(summary.action_items.iter().map(|item| item.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");

        if looks_shredded(&prose) {
            return Err(anyhow!(
                "the summary came back garbled — its words are broken into fragments. \
                 Nothing was saved and the transcript and audio are untouched. Summarise \
                 again to ask for another."
            ));
        }

        Ok(summary)
    }

    /// The full markdown to store, with action items appended as a section.
    pub fn to_markdown(&self, speaker: Option<&str>, sections: &[Section]) -> String {
        let speaker = speaker_or_default(speaker);
        let mut markdown = repair_escaped_newlines(self.summary_md.trim());
        // The model fills the field whatever was ticked, because the schema requires it.
        // Whether it is rendered is the user's choice.
        if !sections.contains(&Section::ActionItems) || self.action_items.is_empty() {
            return markdown;
        }
        markdown.push_str("\n\n## Action items\n\n");
        for item in &self.action_items {
            let owner = match item.owner.as_str() {
                "you" => speaker,
                "them" => "Them",
                _ => "Unassigned",
            };
            markdown.push_str(&format!("- **{owner}** — {}\n", item.text.trim()));
        }
        markdown
    }
}

/// Whether summaries are available right now. The UI uses this to explain the absence of
/// a summary rather than showing a broken button.
pub fn is_available() -> bool {
    secrets::has_summary_key()
}

/// Which service generates summaries.
///
/// Two providers rather than one because the choice is the user's: it is their key, their
/// account, and their data leaving the machine. Everything else in the app is identical
/// either way — only this one call differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    Gemini,
}

impl Provider {
    pub fn current() -> Self {
        match secrets::summary_provider().as_str() {
            "gemini" => Provider::Gemini,
            _ => Provider::Anthropic,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Provider::Anthropic => DEFAULT_MODEL,
            Provider::Gemini => DEFAULT_GEMINI_MODEL,
        }
    }

    /// The models to try, in order. One for Anthropic: it does not shed load onto a
    /// preview model the way an alias hot-swapped to the newest Flash does, and 529 is
    /// already handled by the retry.
    pub fn models(self) -> &'static [&'static str] {
        match self {
            Provider::Anthropic => &[DEFAULT_MODEL],
            Provider::Gemini => GEMINI_MODELS,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Gemini => "gemini",
        }
    }
}

/// Generates a summary from an event's transcript.
///
/// Blocking; call it from a worker thread. Returns a clear error when there is no key,
/// no transcript, or the API declines — the caller shows these to the user verbatim.
/// A summary, and the model that actually produced it.
///
/// The name is returned rather than assumed because the caller's first choice may have
/// been out of capacity — `events.model_used` must record what answered, not what was
/// asked first.
pub struct Summarized {
    pub summary: Summary,
    pub model: &'static str,
}

/// Everything the model is told, assembled once for a pass.
///
/// Built before a provider is chosen, because neither provider changes a word of it —
/// they differ only in where the two strings are posted. Built once rather than per
/// attempt, so a retry and a walk down the model list cannot send subtly different
/// instructions than the attempt before them.
struct Prompts {
    system: String,
    user: String,
}

/// One structured request to whichever provider is configured: the prompts, the shape
/// the answer must take, and how to name the job in an error.
///
/// Summaries and sorting a backup (`classify`) both go through here, so the retry, the
/// model walk, the refusal and truncation checks and the rule against echoing the
/// request into an error are written once.
pub(crate) struct Job<'a> {
    pub system: &'a str,
    pub user: &'a str,
    /// The answer's shape for Anthropic, in JSON Schema.
    pub schema: serde_json::Value,
    /// The same shape in the dialect Gemini accepts.
    pub gemini_schema: serde_json::Value,
    pub max_tokens: u32,
    /// What was being asked, for an error: "summarise this recording".
    pub task: &'static str,
}

/// Sends `job` to the configured provider across `models`, returning the answer's JSON
/// text and the model that produced it.
pub(crate) fn complete(
    job: &Job,
    models: &[&'static str],
    report: impl FnMut(RetryNotice),
) -> Result<(String, &'static str)> {
    match Provider::current() {
        Provider::Anthropic => across_models(models, report, |model| complete_anthropic(job, model)),
        Provider::Gemini => across_models(models, report, |model| complete_gemini(job, model)),
    }
}

pub fn summarize(
    segments: &[Segment],
    markers: &[(Marker, i64, i64)],
    models: &[&'static str],
    speaker: Option<&str>,
    sections: &[Section],
    report: impl FnMut(RetryNotice),
) -> Result<Summarized> {
    // Refused rather than quietly defaulted. The tab disables the button with nothing
    // ticked, so reaching here means something is wrong upstream, and substituting a
    // summary the user did not ask for would hide it.
    if sections.is_empty() {
        return Err(anyhow!(
            "choose at least one section to include before generating a summary"
        ));
    }

    let speaker = speaker_or_default(speaker);
    let transcript = render_transcript(segments, markers, Some(speaker));
    if transcript.trim().is_empty() {
        return Err(anyhow!(
            "this recording has no transcript yet, and summaries are written from the \
             transcript"
        ));
    }

    let prompts = Prompts {
        system: system_prompt(speaker, sections),
        user: user_prompt(&transcript, speaker),
    };
    let job = Job {
        system: &prompts.system,
        user: &prompts.user,
        schema: schema(),
        gemini_schema: gemini_schema(),
        max_tokens: MAX_TOKENS,
        task: "summarise this recording",
    };

    let (text, model) = complete(&job, models, report)?;
    let summary =
        Summary::parse(&text).context("the model's summary did not match the expected shape")?;
    Ok(Summarized { summary, model })
}

fn complete_anthropic(job: &Job, model: &str) -> Result<String> {
    let key = secrets::api_key()?.ok_or_else(|| {
        anyhow!(
            "no Anthropic API key is set. Add one in settings — everything else in \
             Hearsay works without it."
        )
    })?;

    let request = serde_json::json!({
        "model": model,
        "max_tokens": job.max_tokens,
        // Ask the API to fall back rather than return a refusal.
        "fallbacks": "default",
        "system": job.system,
        // A JSON schema instead of asking for markdown and parsing it back out: the
        // title and the action items arrive as separate fields rather than as headings
        // this code would have to find.
        "output_config": {
            "format": {
                "type": "json_schema",
                "schema": &job.schema,
            }
        },
        "messages": [{
            "role": "user",
            "content": job.user,
        }],
    });

    let client = reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("could not build the HTTP client")?;

    let response = client
        .post(API_URL)
        .header("x-api-key", &key)
        .header("anthropic-version", API_VERSION)
        .header("anthropic-beta", FALLBACK_BETA)
        .header("content-type", "application/json")
        .json(&request)
        .send()
        .context("could not reach the Anthropic API")?;

    let status = response.status();
    // Read before the body: `json()` consumes the response, and a `retry-after` lives up
    // here.
    let asked = asked_wait_header(response.headers());
    let body: serde_json::Value = response
        .json()
        .context("the Anthropic API returned a response that could not be read")?;

    if !status.is_success() {
        // Report what the API said, but never echo the request — it contains the
        // transcript, and the headers contain the key.
        let message = body
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no detail given");
        if is_transient(status.as_u16()) {
            return Err(Busy {
                provider: "the Anthropic API",
                status: status.as_u16(),
                message: message.to_string(),
                retry_after: asked.or_else(|| asked_wait_body(&body)),
            }
            .into());
        }
        return Err(anyhow!("the Anthropic API rejected the request ({status}): {message}"));
    }

    // Check why generation stopped before reading any content: a refusal comes back as
    // a successful response with empty or partial content.
    match body.get("stop_reason").and_then(serde_json::Value::as_str) {
        Some("refusal") => {
            return Err(anyhow!(
                "the model declined to {}. The transcript and audio are untouched.",
                job.task
            ))
        }
        Some("max_tokens") => {
            return Err(anyhow!(
                "the answer was cut short because the recording is very long, so the \
                 model could not {}.",
                job.task
            ))
        }
        _ => {}
    }

    let text = body
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .find(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        })
        .and_then(|block| block.get("text"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("the model returned no text"))?;

    Ok(text.to_string())
}

/// The same job against Google's Gemini API.
///
/// A different shape entirely — the schema lives in `generationConfig.responseSchema`,
/// the system prompt in `systemInstruction`, and the answer comes back nested under
/// `candidates`. Only this function knows any of that.
fn complete_gemini(job: &Job, model: &str) -> Result<String> {
    across_thinking_dialects(|thinking| complete_gemini_once(job, model, thinking))
}

fn complete_gemini_once(
    job: &Job,
    model: &str,
    thinking: Option<&serde_json::Value>,
) -> Result<String> {
    let key = secrets::gemini_key()?.ok_or_else(|| {
        anyhow!(
            "no Gemini API key is set. Add one in settings — everything else in Hearsay \
             works without it."
        )
    })?;

    let mut generation_config = serde_json::json!({
        // Set here as it is on the chat path: without it the model's own default ceiling
        // applies, which is lower than MAX_TOKENS, and a long summary comes back
        // truncated as a MAX_TOKENS finish with the work already paid for.
        "maxOutputTokens": job.max_tokens,
        "responseMimeType": "application/json",
        "responseSchema": &job.gemini_schema,
    });
    // Nested, not beside `maxOutputTokens` — see `thinking_config`.
    if let Some(hint) = thinking {
        generation_config["thinkingConfig"] = hint.clone();
    }

    let request = serde_json::json!({
        "systemInstruction": { "parts": [{ "text": job.system }] },
        "contents": [{
            "role": "user",
            "parts": [{ "text": job.user }],
        }],
        "generationConfig": generation_config,
    });

    let client = reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("could not build the HTTP client")?;

    let response = client
        .post(format!("{GEMINI_URL}/{model}:generateContent"))
        // In the header, not the query string: a key in a URL ends up in logs.
        .header("x-goog-api-key", &key)
        .header("content-type", "application/json")
        .json(&request)
        .send()
        .context("could not reach the Gemini API")?;

    let status = response.status();
    // Read before the body: `json()` consumes the response, and a `retry-after` lives up
    // here.
    let asked = asked_wait_header(response.headers());
    let body: serde_json::Value = response
        .json()
        .context("the Gemini API returned a response that could not be read")?;

    if !status.is_success() {
        let message = body
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no detail given");
        // Before the busy check: a spent daily quota is a 429 too, and waiting it out
        // would sit through every retry on a model that cannot answer until tomorrow.
        if gemini_daily_quota_spent(status.as_u16(), &body) {
            return Err(QuotaSpent {
                provider: "the Gemini API",
                model: model.to_string(),
                resets_in: asked_wait_body(&body),
            }
            .into());
        }
        if is_transient(status.as_u16()) {
            return Err(Busy {
                provider: "the Gemini API",
                status: status.as_u16(),
                message: message.to_string(),
                retry_after: asked.or_else(|| asked_wait_body(&body)),
            }
            .into());
        }
        if rejected_the_thinking_hint(status.as_u16(), message) {
            return Err(ThinkingRejected {
                message: message.to_string(),
            }
            .into());
        }
        if status.as_u16() == 404 {
            // Typed, so the caller moves to the next candidate rather than reporting a
            // retired model as a failure.
            return Err(ModelGone {
                provider: "the Gemini API",
                model: model.to_string(),
                message: message.to_string(),
            }
            .into());
        }
        return Err(anyhow!("the Gemini API rejected the request ({status}): {message}"));
    }

    let candidate = body
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|list| list.first())
        .ok_or_else(|| anyhow!("Gemini returned no answer"))?;

    // Same reason as the Anthropic path: find out why it stopped before reading content.
    match candidate.get("finishReason").and_then(serde_json::Value::as_str) {
        Some("SAFETY") | Some("PROHIBITED_CONTENT") => {
            return Err(anyhow!(
                "Gemini declined to {}. The transcript and audio are untouched.",
                job.task
            ))
        }
        Some("MAX_TOKENS") => {
            return Err(anyhow!(
                "the answer was cut short because the recording is very long, so Gemini \
                 could not {}.",
                job.task
            ))
        }
        _ => {}
    }

    let text = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(serde_json::Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(|part| part.get("text"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("Gemini returned no text"))?;

    Ok(text.to_string())
}

/// The same fields as [`schema`], in the dialect Gemini accepts.
///
/// Gemini uses uppercase type names and rejects `additionalProperties`, so the schema
/// cannot simply be shared between the two providers.
fn gemini_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "OBJECT",
        "properties": {
            "title": { "type": "STRING" },
            "summary_md": { "type": "STRING" },
            "action_items": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "text": { "type": "STRING" },
                        "owner": { "type": "STRING", "enum": ["you", "them", "unassigned"] },
                    },
                    "required": ["text", "owner"],
                },
            },
        },
        "required": ["title", "summary_md", "action_items"],
        "propertyOrdering": ["title", "summary_md", "action_items"],
    })
}

fn schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "description": "A specific title of at most 60 characters, in sentence case.",
            },
            "summary_md": {
                "type": "string",
                "description": "The summary in markdown, using ## headings. No title heading.",
            },
            "action_items": {
                "type": "array",
                "description": "Commitments actually made. Empty if none were.",
                "items": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "owner": { "type": "string", "enum": ["you", "them", "unassigned"] },
                    },
                    "required": ["text", "owner"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["title", "summary_md", "action_items"],
        "additionalProperties": false,
    })
}

/// The opening of every prompt, whatever sections were asked for.
///
/// Fixed, and not one of the things a section can change: it establishes who `{name}`
/// and `Them` are in the transcript, and a section that quietly dropped that would have
/// every line attributed to the wrong person.
const PROMPT_PREAMBLE: &str = "\
You summarise recordings for {name}, who was there and recorded them.

In the transcript, `{name}` is them and `Them` is everyone else.

The transcript comes from automatic speech recognition, so expect mangled names, wrong \
homophones, and missing punctuation. Read through those errors rather than quoting them.

Write for someone who was in the room and wants to remember it — not for someone who \
missed it. Leave out the greetings, the scheduling chatter, and anything that would be \
obvious to a person who was there.

Write `summary_md` as markdown. Each bullet is one fact, one line. Nest at most one \
level deep. Use sentence case in headings. Keep it proportionate: a ten-minute call \
needs a handful of bullets, not a report.

Write only the sections asked for below, in the order they are given, and nothing else. \
Never write a heading you have nothing substantial to put under — leave the section out \
instead of padding it.";

/// The close of every prompt. Fixed for the reasons §8a and §8 give.
///
/// The marker rules are the load-bearing part. A stretch of `[no microphone]` is not
/// {name} staying quiet, and a section that judges how they did must not mark them down
/// for silence that was never recorded — §8's rule that a gap must never become an
/// assertion about somebody's behaviour. Welded to every section, including the ones
/// that are asked for an opinion.
const PROMPT_ACCURACY: &str = "\
## Accuracy

Only record what the transcript supports. If something was discussed without being \
settled, say it was left open rather than inventing a resolution. Where the transcript \
is too garbled to interpret, leave it out instead of guessing.

Do not write an action items heading. Action items are a separate field and are \
rendered on their own. Fill that field with the commitments someone actually made, not \
topics that were mentioned. Attribute each to `you` (meaning {name}) or `them`, and use \
`unassigned` when nobody clearly took it — never guess a name.

A line reading `[mic muted]` means {name} deliberately muted their microphone. Their \
side of the conversation is missing there. Do not speculate about what was said.

`[no microphone]` means the recording was not capturing {name} at all for that stretch \
— they may have been speaking, and none of it was recorded. Do not treat it as {name} \
staying quiet, and do not speculate about what they said. `[system audio not captured]` \
is the same absence on the other side, for a second or so while the recording was \
switched over.

Where a section asks you to judge how {name} did, judge only what the transcript shows \
them saying. A stretch they were not recorded for is not evidence about them, in either \
direction.";

/// One section a summary can be asked for.
///
/// The user ticks these in the Summary tab before generating; the wording behind each
/// one lives here and is never shown to them. §8a's prompt was a single string because
/// "a prompt split across a dozen `push_str` calls is a prompt nobody edits" — that
/// still holds, so each section is one editable paragraph rather than a set of flags
/// assembled into a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    /// What the conversation was about, under headings named after it. The default.
    Overview,
    /// Every question asked and the answer it got.
    QuestionsAndAnswers,
    /// The small details that are easy to lose. The default alongside `Overview`.
    WorthRemembering,
    /// Where it went badly for the recorder, and what to do differently.
    Struggles,
    /// How the recorder came across, assessed. For an interview.
    Performance,
    /// The commitments made. Rendered from the schema field, not written by the model.
    ActionItems,
}

impl Section {
    /// Every section, in the order they are offered and the order they render in.
    pub const ALL: &'static [Section] = &[
        Section::Overview,
        Section::QuestionsAndAnswers,
        Section::WorthRemembering,
        Section::Struggles,
        Section::Performance,
        Section::ActionItems,
    ];

    /// What a summary contains when nothing has been ticked — today's summary exactly,
    /// so someone who never opens the checkboxes sees no change.
    pub fn defaults() -> Vec<Section> {
        vec![
            Section::Overview,
            Section::WorthRemembering,
            Section::ActionItems,
        ]
    }

    /// The stable name used over IPC and in the stored preference. Never shown.
    pub fn id(self) -> &'static str {
        match self {
            Section::Overview => "overview",
            Section::QuestionsAndAnswers => "questions_and_answers",
            Section::WorthRemembering => "worth_remembering",
            Section::Struggles => "struggles",
            Section::Performance => "performance",
            Section::ActionItems => "action_items",
        }
    }

    /// The checkbox label.
    pub fn label(self) -> &'static str {
        match self {
            Section::Overview => "Overview",
            Section::QuestionsAndAnswers => "Questions and answers",
            Section::WorthRemembering => "Worth remembering",
            Section::Struggles => "What I struggled with",
            Section::Performance => "How I did",
            Section::ActionItems => "Action items",
        }
    }

    /// One line under the label, saying what ticking it gets you.
    pub fn description(self) -> &'static str {
        match self {
            Section::Overview => "What the conversation was about",
            Section::QuestionsAndAnswers => "Every question asked, and the answer it got",
            Section::WorthRemembering => "Names, dates, numbers and details worth keeping",
            Section::Struggles => "Where it went badly, and what to do differently",
            Section::Performance => "How you came across, assessed — for an interview",
            Section::ActionItems => "What was committed to, and by whom",
        }
    }

    /// Whether this section is the app's judgement rather than a record of what was said.
    ///
    /// Surfaced next to the checkbox and beside the rendered section. §8a's rule is that
    /// nothing is invented, and these two sections are the exception that proves it: an
    /// assessment is not in the transcript by definition. It must never be mistaken
    /// later for something somebody actually said.
    pub fn is_opinion(self) -> bool {
        matches!(self, Section::Struggles | Section::Performance)
    }

    /// The paragraph added to the prompt, or `None` for a section the model is not asked
    /// to write.
    ///
    /// `ActionItems` is `None`: §8a keeps commitments in their own schema field, never a
    /// heading the model writes, so ticking it changes what `to_markdown` renders rather
    /// than what the model is told.
    fn instruction(self) -> Option<&'static str> {
        Some(match self {
            Section::Overview => "\
Instead of a single heading, choose two to four `##` headings that name what this \
particular conversation was actually about, and put bullets under them. Do not reuse a \
fixed template. A recruiting session might want `The role` and `How to apply`; a coffee \
chat might want `About Dana` and `Advice she gave`; a project meeting might want `What \
we decided` and `Still open`. Name the heading after the thing discussed, so the summary \
is skimmable months later.",
            Section::QuestionsAndAnswers => "\
Under a `## Questions and answers` heading, list every question that was asked and the \
answer it got, in the order they came up — one bullet per exchange, the question in bold \
and then the answer. Include both the questions {name} asked and the questions asked of \
them. Where a question was asked and never answered, say so rather than leaving it out.",
            Section::WorthRemembering => "\
Under a `## Worth remembering` heading, list the small concrete details that are easy to \
forget and useful later: names and roles, companies, deadlines and dates, numbers, tools \
or links mentioned, and the personal details worth recalling next time, like where \
someone studied or what they are working on.",
            Section::Struggles => "\
Under a `## What I struggled with` heading, say where {name} had difficulty and what \
they might do differently. Point at what they actually said — a question they could not \
answer, an explanation that did not land, a point conceded too quickly, a place they \
talked past someone. This is your assessment rather than a record of what was said, so \
ground every point in something in the transcript. If they did not visibly struggle, say \
so rather than inventing something to fill the section.",
            Section::Performance => "\
Under a `## How I did` heading, assess how {name} came across, as an interviewer would. \
Cover what they did well, what weakened them, and give an overall verdict. This is your \
opinion, not something the transcript states, so ground every point in something they \
actually said. Be straight with them — a rating that flatters is no use. Where the \
recording is too thin to judge, say so rather than rating them anyway.",
            Section::ActionItems => return None,
        })
    }
}

/// The default label for the recorder when no name has been set.
pub const DEFAULT_SPEAKER: &str = "You";

/// Resolves the name to address the recorder by, falling back to [`DEFAULT_SPEAKER`].
pub(crate) fn speaker_or_default(speaker: Option<&str>) -> &str {
    match speaker {
        Some(name) if !name.trim().is_empty() => name.trim(),
        _ => DEFAULT_SPEAKER,
    }
}

/// Assembles the instructions for one pass from the sections that were ticked.
///
/// A fixed frame with a swappable middle: the preamble that says who is who and the
/// accuracy rules that §8 and §8a make non-negotiable sit either side of the sections,
/// and no combination of ticks can drop either. `{name}` is substituted last, across the
/// whole assembly, so a section's own paragraph can use it too.
fn system_prompt(speaker: &str, sections: &[Section]) -> String {
    let mut prompt = String::from(PROMPT_PREAMBLE);
    prompt.push_str("\n\n## Sections\n\n");

    let mut asked = 0;
    for section in sections {
        if let Some(instruction) = section.instruction() {
            prompt.push_str(instruction);
            prompt.push_str("\n\n");
            asked += 1;
        }
    }

    // Only `ActionItems` was ticked, which the model does not write. Say so rather than
    // leaving the section list empty, which reads as an instruction gone missing.
    if asked == 0 {
        prompt.push_str(
            "No prose sections were asked for. Leave `summary_md` empty and fill only \
             the action items.\n\n",
        );
    }

    prompt.push_str(PROMPT_ACCURACY);
    prompt.replace("{name}", speaker)
}

/// The user turn. Separate from the system prompt so the transcript is clearly data.
fn user_prompt(transcript: &str, speaker: &str) -> String {
    format!(
        "Here is the transcript of a recording.\n\n\
         `{speaker}` is the person who recorded it; `Them` is everyone else.\n\n\
         <transcript>\n{transcript}\n</transcript>"
    )
}

/// Why a stretch of the recording has no speech in it.
///
/// Three different absences that all look like silence in the audio and mean quite
/// different things to a reader. Collapsing them would have the transcript assert things
/// that are not true: that someone chose to go quiet when in fact nothing was recording
/// them, or that a room fell silent when in fact the tap was down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// The microphone was open and deliberately silenced. §5.
    Muted,
    /// No microphone was open at all — the recording was listening only for this
    /// stretch, so nothing said in the room could have reached disk. §4.
    NoMicrophone,
    /// The system tap was down while a microphone was being opened. §4. Under a second,
    /// and the only stretch where it is the *other* side that is missing.
    SystemGap,
}

impl Marker {
    /// The kind string stored in `capture_spans`, or `None` for a mute span, which has a
    /// table of its own.
    pub fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            crate::db::NO_MICROPHONE => Some(Marker::NoMicrophone),
            crate::db::SYSTEM_AUDIO_GAP => Some(Marker::SystemGap),
            _ => None,
        }
    }

    fn render(self, start: i64, end: i64) -> String {
        match self {
            Marker::Muted => format!("[{}] [mic muted until {}]\n", clock(start), clock(end)),
            Marker::NoMicrophone => format!(
                "[{}] [no microphone until {}]\n",
                clock(start),
                clock(end)
            ),
            // A duration, not an end time. This gap is always well under a second, so
            // `MM:SS until MM:SS` would print the same clock twice and read as though
            // nothing had been missed at all.
            Marker::SystemGap => format!(
                "[{}] [system audio not captured for {}]\n",
                clock(start),
                brief(end - start)
            ),
        }
    }
}

/// Every marked stretch of a recording, in the order they occurred.
///
/// Takes both tables because a transcript needs all of them at once, and building the
/// list is the same three lines at every call site otherwise.
pub fn markers(
    mute_spans: &[crate::db::MuteSpan],
    capture_spans: &[crate::db::CaptureSpan],
) -> Vec<(Marker, i64, i64)> {
    let mut all: Vec<(Marker, i64, i64)> = mute_spans
        .iter()
        .map(|span| (Marker::Muted, span.start_ms, span.end_ms))
        .collect();
    all.extend(capture_spans.iter().filter_map(|span| {
        Marker::from_kind(&span.kind).map(|marker| (marker, span.start_ms, span.end_ms))
    }));
    all.sort_by_key(|(_, start, _)| *start);
    all
}

/// Renders segments and marked stretches into the text the model reads.
///
/// Timestamps are included so the summary can be traced back to the recording, and every
/// marked stretch is placed in the timeline where it happened, so a gap in the
/// conversation is never mistaken for silence — and so the reason for the gap travels
/// with it.
pub fn render_transcript(
    segments: &[Segment],
    markers: &[(Marker, i64, i64)],
    speaker: Option<&str>,
) -> String {
    let speaker_label = speaker_or_default(speaker);
    #[derive(Debug)]
    enum Line<'a> {
        Spoken(&'a Segment),
        Marked(Marker, i64, i64),
    }

    let mut lines: Vec<Line<'_>> = segments.iter().map(Line::Spoken).collect();
    lines.extend(
        markers
            .iter()
            .map(|(marker, start, end)| Line::Marked(*marker, *start, *end)),
    );
    lines.sort_by_key(|line| match line {
        Line::Spoken(segment) => segment.start_ms,
        Line::Marked(_, start, _) => *start,
    });

    let mut out = String::new();
    for line in lines {
        match line {
            Line::Spoken(segment) => {
                let speaker = if segment.channel == "mic" { speaker_label } else { "Them" };
                out.push_str(&format!(
                    "[{}] {speaker}: {}\n",
                    clock(segment.start_ms),
                    segment.text.trim()
                ));
            }
            Line::Marked(marker, start, end) => out.push_str(&marker.render(start, end)),
        }
    }
    out
}

/// A short stretch as a person would say it: "0.6s", "1.2s".
fn brief(ms: i64) -> String {
    format!("{:.1}s", ms.max(0) as f64 / 1000.0)
}

fn clock(ms: i64) -> String {
    let total = (ms.max(0) / 1000) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// 503 is what Gemini returns when it is out of capacity, and 529 is Anthropic's.
    /// Neither is a verdict on the request, so neither should read as a rejection.
    #[test]
    fn a_busy_provider_is_told_apart_from_a_rejected_request() {
        for status in [429, 500, 502, 503, 504, 529] {
            assert!(is_transient(status), "{status} should be worth trying again");
        }
        for status in [400, 401, 403, 404, 413, 422] {
            assert!(
                !is_transient(status),
                "{status} is a verdict on the request and must not be resent"
            );
        }
    }

    #[test]
    fn a_provider_that_is_busy_once_is_tried_again() {
        let sent = Cell::new(0u32);
        let outcome = retrying(Duration::ZERO, ignore_retries, || {
            sent.set(sent.get() + 1);
            if sent.get() == 1 {
                return Err(Busy {
                    provider: "the Gemini API",
                    status: 503,
                    message: "high demand".to_string(),
                    retry_after: None,
                }
                .into());
            }
            Ok("summary")
        });

        assert_eq!(outcome.expect("the second attempt should have landed"), "summary");
        assert_eq!(sent.get(), 2, "it should have been sent exactly twice");
    }

    /// A rejection resent is the same rejection, and the request carries the transcript —
    /// so sending it again would upload it a second time for an answer already known.
    #[test]
    fn a_rejected_request_is_not_sent_again() {
        let sent = Cell::new(0u32);
        let outcome: Result<()> = retrying(Duration::ZERO, ignore_retries, || {
            sent.set(sent.get() + 1);
            Err(anyhow!("the Gemini API rejected the request (401): bad key"))
        });

        assert!(outcome.is_err());
        assert_eq!(sent.get(), 1, "a rejection must be reported, not retried");
    }

    #[test]
    fn a_provider_that_stays_busy_is_reported_with_what_it_said() {
        let sent = Cell::new(0u32);
        let outcome: Result<()> = retrying(Duration::ZERO, ignore_retries, || {
            sent.set(sent.get() + 1);
            Err(Busy {
                provider: "the Gemini API",
                status: 503,
                message: "high demand".to_string(),
                retry_after: None,
            }
            .into())
        });

        let error = format!("{:#}", outcome.expect_err("it never succeeded"));
        assert_eq!(sent.get(), SEND_ATTEMPTS, "it should stop after SEND_ATTEMPTS");
        assert!(error.contains("503"), "the status should survive: {error}");
        assert!(error.contains("high demand"), "so should the provider's words: {error}");
        assert!(
            error.contains("untouched"),
            "and it should say nothing was lost: {error}"
        );
        assert!(
            !error.contains("  "),
            "and it should read as a sentence, not a wrapped literal: {error}"
        );
    }

    /// A provider that names its own delay knows something this code does not. Ignoring
    /// it is what had three attempts span six seconds against a spike the provider had
    /// said to come back to later.
    #[test]
    fn a_provider_that_names_a_delay_is_taken_at_its_word() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "25".parse().expect("a valid header value"));
        assert_eq!(
            asked_wait_header(&headers),
            Some(Duration::from_secs(25)),
            "the header should be read"
        );

        let body = serde_json::json!({
            "error": {
                "code": 429,
                "details": [
                    { "@type": "type.googleapis.com/google.rpc.QuotaFailure" },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "17s",
                    },
                ],
            }
        });
        assert_eq!(
            asked_wait_body(&body),
            Some(Duration::from_secs(17)),
            "Google's RetryInfo should be read too"
        );
    }

    /// A provider that says nothing, or says something unusable, must leave the doubling
    /// wait in place rather than collapse it to no wait at all.
    #[test]
    fn a_provider_that_names_nothing_usable_falls_back() {
        let empty = reqwest::header::HeaderMap::new();
        assert_eq!(asked_wait_header(&empty), None);

        let mut headers = reqwest::header::HeaderMap::new();
        // The HTTP-date form, deliberately not read: it is on the provider's clock.
        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().expect("a valid header value"),
        );
        assert_eq!(asked_wait_header(&headers), None);

        headers.insert("retry-after", "0".parse().expect("a valid header value"));
        assert_eq!(asked_wait_header(&headers), None, "zero says nothing");

        headers.insert("retry-after", "-5".parse().expect("a valid header value"));
        assert_eq!(asked_wait_header(&headers), None, "and neither does a negative");

        assert_eq!(asked_wait_body(&serde_json::json!({ "error": {} })), None);
    }

    /// A model that does not know `thinkingLevel` rejects the request with a 400 naming
    /// the field. That is a rejection of the hint, not of the transcript — and the older
    /// candidates in the model list are exactly the ones that will do it.
    #[test]
    fn a_model_that_will_not_take_one_thinking_dialect_is_offered_the_next() {
        let sent = std::cell::RefCell::new(Vec::new());
        let outcome = across_thinking_dialects(|thinking| {
            sent.borrow_mut().push(thinking.cloned());
            // As Gemini 2.5 does: it knows `thinkingBudget` and not `thinkingLevel`.
            if thinking.and_then(|hint| hint.get("thinkingLevel")).is_some() {
                return Err(ThinkingRejected {
                    message: "Unknown name \"thinkingLevel\"".to_string(),
                }
                .into());
            }
            Ok("summary")
        });

        assert_eq!(outcome.expect("the second dialect should have landed"), "summary");
        assert_eq!(
            *sent.borrow(),
            vec![
                Some(serde_json::json!({ "thinkingLevel": THINKING_LEVEL })),
                Some(serde_json::json!({ "thinkingBudget": THINKING_BUDGET })),
            ],
            "the newer dialect first, then the older one — not straight to no hint"
        );
    }

    /// The bug this ladder was written for: put flat in `generationConfig` the field is an
    /// unknown name, the request is quietly resent without it, and the model runs at its
    /// default medium with nothing on screen to say the hint was dropped.
    #[test]
    fn the_thinking_hint_is_nested_where_the_api_expects_it() {
        let hint = thinking_config(0).expect("the first dialect names a level");
        assert!(
            hint.get("thinkingLevel").is_some(),
            "the level belongs inside the thinkingConfig object: {hint}"
        );
        assert!(
            thinking_config(1)
                .expect("the second dialect names a budget")
                .get("thinkingBudget")
                .is_some(),
            "the older dialect is a token budget"
        );
        assert!(
            thinking_config(THINKING_DIALECTS - 1).is_none(),
            "the last resort is no hint at all"
        );
    }

    /// Every dialect refused means the model takes none of them — which is a request
    /// worth sending anyway, just slower.
    #[test]
    fn a_model_that_refuses_every_dialect_is_still_sent_the_request() {
        let sent = Cell::new(0u32);
        let outcome: Result<&str> = across_thinking_dialects(|thinking| {
            sent.set(sent.get() + 1);
            if thinking.is_some() {
                return Err(ThinkingRejected {
                    message: "Unknown name".to_string(),
                }
                .into());
            }
            Ok("summary")
        });

        assert_eq!(outcome.expect("the hintless send should have landed"), "summary");
        assert_eq!(sent.get(), THINKING_DIALECTS as u32);
    }

    /// One retry, not a loop, and only for that one field. Everything else the provider
    /// objects to is its verdict on the request.
    #[test]
    fn any_other_rejection_is_not_sent_again() {
        let sent = Cell::new(0u32);
        let outcome: Result<()> = across_thinking_dialects(|_| {
            sent.set(sent.get() + 1);
            Err(anyhow!("the Gemini API rejected the request (400): transcript too long"))
        });

        assert!(outcome.is_err());
        assert_eq!(sent.get(), 1, "a real rejection must not be resent");
    }

    /// Matched on the field name, so an unrelated 400 is still reported as one.
    #[test]
    fn only_a_400_naming_the_field_counts_as_the_hint_being_refused() {
        assert!(rejected_the_thinking_hint(400, "Unknown name \"thinkingLevel\""));
        assert!(rejected_the_thinking_hint(400, "Invalid thinking_level value"));
        assert!(
            !rejected_the_thinking_hint(400, "The input token count exceeds the maximum"),
            "an over-long transcript is not the hint being refused"
        );
        assert!(
            !rejected_the_thinking_hint(503, "thinking is busy"),
            "a busy provider is a wait, and must stay one"
        );
    }

    /// A model that escapes its own newlines inside the JSON leaves a summary with every
    /// heading and bullet intact and none of them rendering — one paragraph instead.
    #[test]
    fn a_body_whose_newlines_arrived_escaped_is_repaired() {
        let summary = Summary {
            title: "Abridge".to_string(),
            summary_md: "## Logistics\\n\\n* Twelve weeks\\n* In San Francisco".to_string(),
            action_items: Vec::new(),
        };

        let markdown = summary.to_markdown(None, &Section::defaults());
        assert_eq!(
            markdown, "## Logistics\n\n* Twelve weeks\n* In San Francisco",
            "the escapes should have become line breaks"
        );
        assert!(
            !markdown.contains("\\n"),
            "no literal escape should survive: {markdown}"
        );
    }

    /// A body the model formatted properly is not touched — including one that happens to
    /// contain a backslash-n, which is likelier to be something that was said.
    #[test]
    fn a_body_with_real_line_breaks_is_left_alone() {
        let spoken = "## Notes\n\n* They typed \\n to mean a newline\n";
        let summary = Summary {
            title: "t".to_string(),
            summary_md: spoken.to_string(),
            action_items: Vec::new(),
        };

        assert_eq!(
            summary.to_markdown(None, &Section::defaults()),
            spoken.trim(),
            "a well-formed body must survive untouched"
        );
    }

    /// The failure that started this: Gemini sheds load on a newly released model as a
    /// 503, which no amount of retrying one name gets past. The next candidate does.
    #[test]
    fn a_model_out_of_capacity_gives_way_to_the_next() {
        let asked = std::cell::RefCell::new(Vec::new());
        let outcome = walking(
            &["gemini-3.5-flash", "gemini-3.6-flash"],
            Duration::ZERO,
            ignore_retries,
            |model| {
                asked.borrow_mut().push(model.to_string());
                if model == "gemini-3.5-flash" {
                    return Err(Busy {
                        provider: "the Gemini API",
                        status: 503,
                        message: "high demand".to_string(),
                        retry_after: None,
                    }
                    .into());
                }
                Ok("summary")
            },
        );

        let (value, model) = outcome.expect("the second model should have answered");
        assert_eq!(value, "summary");
        assert_eq!(model, "gemini-3.6-flash", "the model that answered is returned");
        assert_eq!(
            asked.borrow().len(),
            SEND_ATTEMPTS as usize + 1,
            "the first is retried to exhaustion before the second is tried at all"
        );
    }

    /// A retired name is not a capacity problem, but it is equally not a verdict on the
    /// request — so it moves on too, which is what keeps a pinned id from rotting.
    #[test]
    fn a_retired_model_gives_way_to_the_next() {
        let outcome = walking(&["gone", "here"], Duration::ZERO, ignore_retries, |model| {
            if model == "gone" {
                return Err(ModelGone {
                    provider: "the Gemini API",
                    model: model.to_string(),
                    message: "not found".to_string(),
                }
                .into());
            }
            Ok(())
        });

        assert_eq!(outcome.expect("the second model should have answered").1, "here");
    }

    /// A rejection is the provider's verdict on what was sent. Walking the whole list
    /// would upload the transcript once per model to collect the same answer.
    #[test]
    fn a_rejected_request_stops_at_the_first_model() {
        let asked = Cell::new(0u32);
        let outcome: Result<((), &str)> =
            walking(&["one", "two"], Duration::ZERO, ignore_retries, |_| {
            asked.set(asked.get() + 1);
            Err(anyhow!("the Gemini API rejected the request (401): bad key"))
        });

        assert!(outcome.is_err());
        assert_eq!(asked.get(), 1, "a bad key must not be tried against every model");
    }

    /// Told only about the last model, an out-of-capacity provider reads as one broken
    /// model — and the user goes looking for a setting to change.
    #[test]
    fn every_model_tried_is_named_when_none_answer() {
        let outcome: Result<((), &str)> = walking(
            &["gemini-3.5-flash", "gemini-flash-latest"],
            Duration::ZERO,
            ignore_retries,
            |_| {
                Err(Busy {
                    provider: "the Gemini API",
                    status: 503,
                    message: "high demand".to_string(),
                    retry_after: None,
                }
                .into())
            },
        );

        let error = format!("{:#}", outcome.expect_err("nothing answered"));
        assert!(error.contains("gemini-3.5-flash"), "{error}");
        assert!(error.contains("gemini-flash-latest"), "{error}");
    }

    /// A 429 as Gemini's free tier sends it once a model's daily count is spent, trimmed
    /// from a real response.
    fn quota_body(quota_id: &str, retry_delay: &str) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "code": 429,
                "message": "You exceeded your current quota, please check your plan and \
                            billing details.",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaMetric":
                                "generativelanguage.googleapis.com/generate_content_free_tier_requests",
                            "quotaId": quota_id,
                            "quotaDimensions": { "location": "global", "model": "gemini-3.6-flash" },
                            "quotaValue": "20"
                        }]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": retry_delay
                    }
                ]
            }
        })
    }

    /// The failure that started this: twenty summaries in a day on the free tier, and the
    /// twenty-first sat through three thirty-second waits before calling the provider busy.
    #[test]
    fn a_spent_daily_quota_is_recognised() {
        let body = quota_body("GenerateRequestsPerDayPerProjectPerModel-FreeTier", "73991s");
        assert!(gemini_daily_quota_spent(429, &body));
        assert_eq!(asked_wait_body(&body), Some(Duration::from_secs(73_991)));
    }

    /// A per-minute limit clears inside the retry's own wait, so it stays a `Busy`.
    #[test]
    fn a_per_minute_limit_is_not_a_spent_quota() {
        let body = quota_body("GenerateRequestsPerMinutePerProjectPerModel-FreeTier", "17s");
        assert!(!gemini_daily_quota_spent(429, &body));
        assert!(!gemini_daily_quota_spent(503, &quota_body("PerDay", "1s")));
        assert!(!gemini_daily_quota_spent(429, &serde_json::json!({ "error": {} })));
    }

    /// Waiting out a quota that resets tomorrow is the one thing the retry must not do. The
    /// next model has a count of its own, so it is tried straight away.
    #[test]
    fn a_spent_quota_moves_on_without_waiting() {
        let asked = std::cell::RefCell::new(Vec::new());
        let outcome = walking(
            &["gemini-3.6-flash", "gemini-3.5-flash-lite"],
            Duration::from_secs(3600),
            |_| panic!("a spent quota must not be retried"),
            |model| {
                asked.borrow_mut().push(model.to_string());
                if model == "gemini-3.6-flash" {
                    return Err(QuotaSpent {
                        provider: "the Gemini API",
                        model: model.to_string(),
                        resets_in: Some(Duration::from_secs(73_991)),
                    }
                    .into());
                }
                Ok("summary")
            },
        );

        assert_eq!(outcome.expect("the next model has its own quota").1, "gemini-3.5-flash-lite");
        assert_eq!(*asked.borrow(), ["gemini-3.6-flash", "gemini-3.5-flash-lite"]);
    }

    /// Reported as busy, a spent quota sends the user back in a minute to the same refusal.
    #[test]
    fn a_walk_that_fails_says_which_model_had_no_quota_left() {
        let outcome: Result<((), &str)> = walking(
            &["gemini-3.6-flash", "gemini-3.7-flash"],
            Duration::ZERO,
            ignore_retries,
            |model| {
                if model == "gemini-3.6-flash" {
                    return Err(QuotaSpent {
                        provider: "the Gemini API",
                        model: model.to_string(),
                        resets_in: Some(Duration::from_secs(73_991)),
                    }
                    .into());
                }
                Err(Busy {
                    provider: "the Gemini API",
                    status: 503,
                    message: "high demand".to_string(),
                    retry_after: None,
                }
                .into())
            },
        );

        let error = format!("{:#}", outcome.expect_err("nothing answered"));
        assert!(error.contains("gemini-3.6-flash (daily quota used up)"), "{error}");
        assert!(error.contains("gemini-3.7-flash (busy)"), "{error}");
    }

    #[test]
    fn a_quota_reset_is_given_in_words() {
        let spent = |resets_in| {
            QuotaSpent { provider: "the Gemini API", model: "m".to_string(), resets_in }
                .to_string()
        };
        assert!(spent(Some(Duration::from_secs(73_991))).ends_with("about 21 hours"));
        assert!(spent(Some(Duration::from_secs(600))).ends_with("about 10 minutes"));
        assert!(spent(None).ends_with("is used up"));
    }

    /// The alias is the backstop and must stay last: it is hot-swapped to whatever Google
    /// shipped most recently, which is the model most likely to be shedding load.
    #[test]
    fn the_alias_is_the_last_resort_not_the_first_choice() {
        assert_eq!(
            GEMINI_MODELS.last(),
            Some(&"gemini-flash-latest"),
            "the alias belongs at the end of the list"
        );
        assert_eq!(
            DEFAULT_GEMINI_MODEL, GEMINI_MODELS[0],
            "the name shown should be the one tried first"
        );
        assert!(
            !GEMINI_MODELS.iter().any(|model| model.contains("preview")
                || model.contains("exp")),
            "a preview model is capacity-starved by definition and must not be a default"
        );
    }

    /// The cap exists so a provider asking for minutes cannot leave the user in front of
    /// a spinner indistinguishable from a hang.
    #[test]
    fn the_asked_wait_wins_over_the_fallback_but_not_over_the_cap() {
        let busy = |retry_after| Busy {
            provider: "the Gemini API",
            status: 503,
            message: "high demand".to_string(),
            retry_after,
        };

        assert_eq!(
            next_wait(&busy(None), Duration::from_secs(5)),
            Duration::from_secs(5),
            "a provider that said nothing leaves the doubling wait alone"
        );
        assert_eq!(
            next_wait(&busy(Some(Duration::from_secs(20))), Duration::from_secs(5)),
            Duration::from_secs(20),
            "a provider that named a delay is waited out"
        );
        assert_eq!(
            next_wait(&busy(Some(Duration::from_secs(1))), Duration::from_secs(5)),
            Duration::from_secs(1),
            "even when its figure is the shorter one"
        );
        assert_eq!(
            next_wait(&busy(Some(Duration::from_secs(600))), Duration::from_secs(5)),
            MAX_ASKED_WAIT,
            "ten minutes asked for must not become ten minutes waited"
        );
    }

    use super::*;

    fn segment(id: i64, channel: &str, start_ms: i64, text: &str) -> Segment {
        Segment {
            id,
            event_id: 1,
            channel: channel.to_string(),
            start_ms,
            end_ms: start_ms + 1000,
            text: text.to_string(),
        }
    }

    /// The name is not decoration: it goes into the prompt, so a summary that says "You"
    /// when a name is set means the plumbing broke.
    #[test]
    fn the_prompt_addresses_the_recorder_by_name() {
        let prompt = system_prompt("Grace", &Section::defaults());
        assert!(prompt.contains("summarise recordings for Grace"));
        assert!(!prompt.contains("{name}"), "a placeholder survived: {prompt}");
        assert!(system_prompt(DEFAULT_SPEAKER, &Section::defaults()).contains("recordings for You"));
    }

    #[test]
    fn an_unset_or_blank_name_falls_back_to_you() {
        assert_eq!(speaker_or_default(None), "You");
        assert_eq!(speaker_or_default(Some("   ")), "You");
        assert_eq!(speaker_or_default(Some("  Grace ")), "Grace");
    }

    #[test]
    fn action_items_are_attributed_to_the_name() {
        let summary = Summary {
            title: "T".into(),
            summary_md: "## Notes\n\n- A thing".into(),
            action_items: vec![ActionItem {
                text: "Send the deck".into(),
                owner: "you".into(),
            }],
        };
        assert!(summary.to_markdown(Some("Grace"), &Section::defaults()).contains("**Grace** — Send the deck"));
        assert!(summary.to_markdown(None, &Section::defaults()).contains("**You** — Send the deck"));
    }

    #[test]
    fn the_transcript_labels_who_was_speaking() {
        let rendered = render_transcript(
            &[
                segment(1, "system", 0, "Welcome everyone"),
                segment(2, "mic", 5_000, "Thanks for having me"),
            ],
            &[],
            Some("Grace"),
        );
        assert!(rendered.contains("[00:00] Them: Welcome everyone"));
        assert!(rendered.contains("[00:05] Grace: Thanks for having me"));
    }

    /// A muted stretch must reach the model, or it will summarise a gap as if nothing
    /// was said there.
    #[test]
    fn muted_stretches_appear_in_the_transcript_sent_to_the_model() {
        let rendered = render_transcript(
            &[
                segment(1, "system", 0, "Any objections?"),
                segment(2, "system", 90_000, "Right, moving on"),
            ],
            &[(Marker::Muted, 10_000, 65_000)],
            None,
        );
        assert!(
            rendered.contains("[00:10] [mic muted until 01:05]"),
            "got: {rendered}"
        );
        // And it must land between the two spoken lines, not at the end.
        let muted_at = rendered.find("mic muted").expect("marker present");
        let moving_on = rendered.find("moving on").expect("later line present");
        assert!(muted_at < moving_on);
    }

    /// The three absences must not read as each other. A stretch nobody was recording is
    /// not a stretch someone chose to go quiet in, and the summary must not describe it
    /// as one.
    #[test]
    fn each_kind_of_absence_says_which_one_it_is() {
        let rendered = render_transcript(
            &[segment(1, "system", 0, "Thanks for coming")],
            &[
                (Marker::NoMicrophone, 0, 60_000),
                (Marker::SystemGap, 60_000, 60_600),
                (Marker::Muted, 120_000, 150_000),
            ],
            Some("Grace"),
        );
        assert!(rendered.contains("[00:00] [no microphone until 01:00]"), "got: {rendered}");
        assert!(
            rendered.contains("[01:00] [system audio not captured for 0.6s]"),
            "got: {rendered}"
        );
        assert!(rendered.contains("[02:00] [mic muted until 02:30]"), "got: {rendered}");
    }

    /// Markers from the two tables have to interleave by time, not sit in table order:
    /// a recording that switched mode twice has them alternating.
    #[test]
    fn markers_from_both_tables_are_ordered_by_when_they_happened() {
        let muted = vec![crate::db::MuteSpan {
            id: 1,
            event_id: 1,
            start_ms: 30_000,
            end_ms: 40_000,
        }];
        let capture = vec![
            crate::db::CaptureSpan {
                id: 1,
                event_id: 1,
                kind: crate::db::NO_MICROPHONE.into(),
                start_ms: 0,
                end_ms: 20_000,
            },
            crate::db::CaptureSpan {
                id: 2,
                event_id: 1,
                kind: crate::db::NO_MICROPHONE.into(),
                start_ms: 90_000,
                end_ms: 120_000,
            },
        ];

        let all = markers(&muted, &capture);
        assert_eq!(
            all,
            vec![
                (Marker::NoMicrophone, 0, 20_000),
                (Marker::Muted, 30_000, 40_000),
                (Marker::NoMicrophone, 90_000, 120_000),
            ]
        );
    }

    /// A kind this build does not know about is left out rather than rendered as a
    /// marker with no meaning. Nothing writes one today; a later migration could.
    #[test]
    fn an_unknown_kind_is_left_out_rather_than_guessed_at() {
        let capture = vec![crate::db::CaptureSpan {
            id: 1,
            event_id: 1,
            kind: "something_later".into(),
            start_ms: 0,
            end_ms: 10,
        }];
        assert!(markers(&[], &capture).is_empty());
    }

    #[test]
    fn action_items_are_rendered_into_the_stored_markdown() {
        let summary = Summary {
            title: "Migration planning".into(),
            summary_md: "## What was decided\n\nWe are moving in November.".into(),
            action_items: vec![
                ActionItem {
                    text: "Draft the rollout plan".into(),
                    owner: "you".into(),
                },
                ActionItem {
                    text: "Confirm the freeze window".into(),
                    owner: "unassigned".into(),
                },
            ],
        };

        let markdown = summary.to_markdown(Some("Grace"), &Section::defaults());
        assert!(markdown.contains("## Action items"));
        assert!(markdown.contains("- **Grace** — Draft the rollout plan"));
        assert!(markdown.contains("- **Unassigned** — Confirm the freeze window"));
    }

    #[test]
    fn a_summary_with_no_commitments_has_no_action_items_section() {
        let summary = Summary {
            title: "Weekly sync".into(),
            summary_md: "Nothing was decided.".into(),
            action_items: vec![],
        };
        assert!(!summary.to_markdown(Some("Grace"), &Section::defaults()).contains("Action items"));
    }

    #[test]
    fn the_schema_forbids_extra_fields() {
        let schema = schema();
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(
            schema["properties"]["action_items"]["items"]["additionalProperties"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn summaries_deserialise_from_the_model_shape() {
        // Three hashes: the JSON contains the sequence `"##` (a quote followed by a
        // markdown heading), which would close a one- or two-hash raw string early.
        let raw = r###"{"title":"Q3 planning","summary_md":"## Decisions\n\nShip in July.",
                        "action_items":[{"text":"Send the doc","owner":"them"}]}"###;
        let summary: Summary = serde_json::from_str(raw).expect("summary parses");
        assert_eq!(summary.title, "Q3 planning");
        assert_eq!(summary.action_items.len(), 1);
        assert_eq!(summary.action_items[0].owner, "them");
    }

    /// Enough clean prose to be judged, with nothing that reads as a fragment.
    fn clean_prose() -> String {
        "The internship runs for twelve weeks in San Francisco, and interns are placed \
         on the core product team so they can ship features to production rather than \
         work on a project that is thrown away at the end of the summer. The stack is \
         Node on the back end and React with TypeScript on the front."
            .to_string()
    }

    /// The failure this guard exists for: well-formed JSON, matching the schema, whose
    /// prose has been broken along its token boundaries.
    #[test]
    fn a_body_whose_words_arrived_in_fragments_is_refused() {
        let body = "## The role and team\n* Lin da leads the re venu e cycl e area , whi \
                    ch hel ps hosp ital s aut omat e documentation to cle ar ins uran ce \
                    and bi llin g clai ms . The tea m is curr entl y spli ttin g int o tw \
                    o: one fo cus ing on the co re pro duc t and one dev elop ing a ne w \
                    cla ims-audi tin g pro duc t.";
        assert!(looks_shredded(body), "fragments this dense are not prose");

        let json = serde_json::json!({
            "title": "Meet and greet",
            "summary_md": body,
            "action_items": [],
        })
        .to_string();

        let error = Summary::parse(&json).expect_err("a shredded body must not be stored");
        let message = format!("{error:#}");
        assert!(
            message.contains("garbled") && message.contains("fragments"),
            "the refusal should say what is wrong with it: {message}"
        );
        assert!(
            message.contains("untouched"),
            "and that nothing was lost: {message}"
        );
    }

    /// The guard must not fire on the summaries it sits in front of every day.
    #[test]
    fn ordinary_prose_is_left_alone() {
        assert!(!looks_shredded(&clean_prose()));

        let json = serde_json::json!({
            "title": "The internship",
            "summary_md": clean_prose(),
            "action_items": [{ "text": "Ask about the start date", "owner": "you" }],
        })
        .to_string();

        Summary::parse(&json).expect("a clean summary must decode");
    }

    /// A single letter is a word in its own right often enough — an initial, a named
    /// option — that a couple of them cannot be the whole signal.
    #[test]
    fn a_few_genuine_single_letters_are_not_shredding() {
        let prose = format!("{} Plan B was raised by J. Smith, alongside option C.", clean_prose());
        assert!(
            !looks_shredded(&prose),
            "initials and named options are ordinary prose"
        );
    }

    /// A share over a handful of words means nothing, so a short body is not judged at
    /// all rather than judged badly.
    #[test]
    fn a_body_too_short_to_judge_is_not_refused() {
        assert!(
            !looks_shredded("A b c d e f g h."),
            "eight words cannot establish that anything is wrong"
        );
    }

    /// The items are measured with the body rather than on their own.
    ///
    /// Shredding hits the whole response at once, and every field of it is too short to
    /// convict alone — this body would not be judged by itself, because a share over
    /// thirty words establishes nothing.
    #[test]
    fn shredded_action_items_are_weighed_with_the_body() {
        let body = "## The role\n* Lin da leads the re venu e cycl e area , whi ch hel ps \
                    hosp ital s aut omat e documentation to cle ar clai ms .";
        assert!(
            !looks_shredded(body),
            "too short to judge on its own: that is the point of this test"
        );

        let json = serde_json::json!({
            "title": "Meet and greet",
            "summary_md": body,
            "action_items": [
                { "text": "As k Amb er abou t the pos sibi lity of a sum mer int erns hip \
                           inst ead of a spr ing place ment dur ing the upc omin g call",
                  "owner": "you" },
            ],
        })
        .to_string();

        Summary::parse(&json)
            .expect_err("the body and the items together are plainly shredded");
    }

    /// And the items cannot drag a real summary down with them. Two fragmented lines
    /// under a clean body stay below the floor, because a handful of loose letters is
    /// not enough to call a summary garbled.
    #[test]
    fn a_clean_body_survives_a_couple_of_ragged_items() {
        let json = serde_json::json!({
            "title": "The internship",
            "summary_md": clean_prose(),
            "action_items": [
                { "text": "Ke ep Lin da upda ted on the off er", "owner": "you" },
            ],
        })
        .to_string();

        Summary::parse(&json).expect("a summary this good must not be thrown away");
    }

    /// The two summaries one meeting produced, from the same model against the same
    /// transcript: the first arrived shredded, and a second press produced the second.
    ///
    /// They are the reason the thresholds are where they are, and they are kept so that
    /// tuning them cannot quietly stop catching the thing they were tuned against. Names
    /// are replaced; every space the shredding left sits exactly where it fell.
    const SHREDDED: &str = include_str!("../tests/fixtures/shredded_summary.md");
    const CLEAN: &str = include_str!("../tests/fixtures/clean_summary.md");

    #[test]
    fn the_summary_that_arrived_shredded_is_still_recognised() {
        assert!(
            looks_shredded(SHREDDED),
            "this is the body the guard was written for"
        );
    }

    /// The same meeting, summarised again. A guard that refused this would cost the user
    /// the good summary as well as the bad one.
    #[test]
    fn the_summary_that_arrived_intact_is_still_accepted() {
        assert!(
            !looks_shredded(CLEAN),
            "this is what a working summary of the same conversation looks like"
        );
    }

    /// Room on both sides of the threshold, so a small change to it does not silently
    /// land on one of these.
    #[test]
    fn the_threshold_sits_well_clear_of_both() {
        let share = |text: &str| {
            let mut words = 0.0;
            let mut stray = 0.0;
            for word in text.split(|c: char| !c.is_alphabetic() && c != '\'' && c != '\u{2019}') {
                let letters = word.chars().filter(|c| c.is_alphabetic()).count();
                if letters == 0 {
                    continue;
                }
                words += 1.0;
                if letters == 1 && !matches!(word, "a" | "A" | "I") {
                    stray += 1.0;
                }
            }
            stray / words
        };

        assert!(
            share(SHREDDED) > SHREDDED_SHARE * 2.0,
            "the shredded body should clear the threshold by a wide margin, not squeak \
             over it: {:.1}%",
            share(SHREDDED) * 100.0
        );
        assert!(
            share(CLEAN) < SHREDDED_SHARE / 2.0,
            "and the clean one should sit far below it: {:.1}%",
            share(CLEAN) * 100.0
        );
    }

    /// Ticking nothing changes nothing: the default set is what the app produced before
    /// the checkboxes existed.
    #[test]
    fn the_defaults_are_todays_summary() {
        let prompt = system_prompt("Grace", &Section::defaults());
        assert!(
            prompt.contains("choose two to four `##` headings"),
            "the overview section should be on by default"
        );
        assert!(
            prompt.contains("## Worth remembering"),
            "and so should worth remembering"
        );
        assert!(
            Section::defaults().contains(&Section::ActionItems),
            "action items rendered before the checkboxes existed and must keep rendering"
        );
    }

    /// Only what was ticked, and the frame around it.
    #[test]
    fn a_section_is_in_the_prompt_only_when_it_is_ticked() {
        let prompt = system_prompt("Grace", &[Section::QuestionsAndAnswers]);
        assert!(prompt.contains("## Questions and answers"));
        assert!(
            !prompt.contains("## Worth remembering"),
            "an unticked section must not be asked for: {prompt}"
        );
        assert!(
            !prompt.contains("choose two to four"),
            "nor the overview"
        );
    }

    /// §8 and §8a: no combination of ticks can drop the rules that keep a gap from
    /// becoming an assertion about somebody.
    #[test]
    fn the_accuracy_rules_survive_every_combination() {
        for sections in [
            Section::defaults(),
            vec![Section::Performance],
            vec![Section::ActionItems],
            Section::ALL.to_vec(),
        ] {
            let prompt = system_prompt("Grace", &sections);
            assert!(
                prompt.contains("[no microphone]") && prompt.contains("Do not speculate"),
                "the marker rules went missing for {sections:?}"
            );
            assert!(
                prompt.contains("Only record what the transcript supports"),
                "the accuracy block went missing for {sections:?}"
            );
            assert!(
                prompt.contains("`Them` is everyone else"),
                "the preamble went missing for {sections:?}"
            );
            assert!(!prompt.contains("{name}"), "a placeholder survived for {sections:?}");
        }
    }

    /// An assessment must still be anchored to what was recorded — marking someone down
    /// for a stretch their microphone was not open for is §8's gap-as-assertion.
    #[test]
    fn a_section_that_judges_is_told_what_it_may_judge_on() {
        let prompt = system_prompt("Grace", &[Section::Performance]);
        assert!(
            prompt.contains("not evidence about them"),
            "an unrecorded stretch must not count against them: {prompt}"
        );
        assert!(Section::Performance.is_opinion());
        assert!(!Section::Overview.is_opinion());
    }

    /// Action items are a schema field, so the model is never asked to write them —
    /// ticking the box alone leaves it with no prose to produce, and it is told that
    /// rather than handed an empty list of sections.
    #[test]
    fn action_items_alone_asks_for_no_prose() {
        let prompt = system_prompt("Grace", &[Section::ActionItems]);
        assert!(prompt.contains("Leave `summary_md` empty"));
        assert!(
            !prompt.contains("Do not write an action items heading")
                || prompt.contains("separate field"),
            "the schema rule stays in the accuracy block either way"
        );
    }

    /// The field is filled whatever was ticked; whether it renders is the user's call.
    #[test]
    fn unticking_action_items_leaves_them_out_of_the_markdown() {
        let summary = Summary {
            title: "Sync".to_string(),
            summary_md: "## What we decided\n* Ship on Friday".to_string(),
            action_items: vec![ActionItem {
                text: "Send the deck".to_string(),
                owner: "you".to_string(),
            }],
        };

        assert!(summary
            .to_markdown(Some("Grace"), &[Section::Overview, Section::ActionItems])
            .contains("Send the deck"));
        assert!(
            !summary
                .to_markdown(Some("Grace"), &[Section::Overview])
                .contains("Send the deck"),
            "unticked action items must not be rendered"
        );
    }
}
