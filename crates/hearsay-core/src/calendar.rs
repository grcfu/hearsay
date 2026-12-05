//! Google Calendar, for naming recordings and offering to start them.
//!
//! **This is the second thing in Hearsay that talks to a network, after summaries.**
//! `CLAUDE.md` §1 says nothing leaves the machine except explicit LLM calls; calendar
//! sync is a deliberate, opt-in exception, and it is written to keep the exception as
//! small as possible:
//!
//! - Off unless the user connects it, and disconnectable at any time.
//! - **Read-only** scope. Hearsay cannot create, change, or delete anything.
//! - Only titles and times are read. Attendees, descriptions and attachments are never
//!   requested or stored.
//! - **Nothing is ever uploaded.** No recording, transcript, or summary is sent to
//!   Google. Data flows one way: in.
//! - Tokens live in the Keychain beside the API key, never in the database or a file.
//!
//! The OAuth flow is the installed-application loopback: a local HTTP server on a
//! random port receives the redirect, so no credential is ever pasted through a browser
//! address bar the user has to trust.

use crate::google::{self, Landing, Tokens};
use crate::secrets;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

pub use crate::google::ClientCredentials;

const EVENTS_ENDPOINT: &str =
    "https://www.googleapis.com/calendar/v3/calendars/primary/events";

/// Read-only. Deliberately the narrowest scope that answers "what am I in right now".
const SCOPE: &str = "https://www.googleapis.com/auth/calendar.readonly";

const LANDING: Landing = Landing {
    connected: "Your calendar is connected",
    foot: "Read-only access to titles and times. <strong>Nothing is ever uploaded \
           to Google</strong> — no recordings, transcripts, or summaries.",
};

/// A calendar entry, reduced to the two fields Hearsay uses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl CalendarEvent {
    /// Milliseconds this event overlaps with the given span. Zero if they do not meet.
    pub fn overlap_ms(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
        let from = self.start.max(start);
        let to = self.end.min(end);
        (to - from).num_milliseconds().max(0)
    }
}

/// Picks the calendar event a recording belongs to.
///
/// Chooses the greatest overlap rather than the nearest start: a recording begun ten
/// minutes late still belongs to the meeting it is inside, not to the one that ended
/// just before it. Returns `None` when nothing meaningfully overlaps, so a recording
/// made outside any meeting is left with its own name rather than borrowing one.
pub fn match_recording<'a>(
    events: &'a [CalendarEvent],
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
) -> Option<&'a CalendarEvent> {
    let duration_ms = (ended_at - started_at).num_milliseconds().max(1);
    // A quarter of the recording, measured against the recording rather than against the
    // meeting. A short recording inside a long meeting still qualifies (all of it
    // overlaps), while a long recording that merely clips the end of the previous
    // meeting does not — which is the case that would otherwise rename it wrongly.
    let required = (duration_ms / 4).max(1);

    events
        .iter()
        .map(|event| (event, event.overlap_ms(started_at, ended_at)))
        .filter(|(_, overlap)| *overlap >= required)
        .max_by_key(|(_, overlap)| *overlap)
        .map(|(event, _)| event)
}

/// The event that is about to start, if one is close enough to offer.
pub fn next_starting<'a>(
    events: &'a [CalendarEvent],
    now: DateTime<Utc>,
    within: ChronoDuration,
) -> Option<&'a CalendarEvent> {
    events
        .iter()
        // Already started but not finished counts: someone opening the laptop two
        // minutes into a call still wants the offer.
        .filter(|event| event.end > now && event.start <= now + within)
        .min_by_key(|event| event.start)
}

// -- the connection ----------------------------------------------------------------

/// Whether the calendar is connected.
pub fn is_connected() -> bool {
    secrets::calendar_tokens().ok().flatten().is_some()
}

/// Forgets the connection. Google keeps its own record of the grant, so this also tells
/// the user where to revoke it on their side.
pub fn disconnect() -> Result<()> {
    secrets::clear_calendar_tokens()?;
    secrets::clear_calendar_client()?;
    Ok(())
}

/// Runs the full sign-in, blocking until the user finishes or the timeout expires.
///
/// The caller opens the URL it is handed; the local server is already listening by then,
/// so there is no race.
pub fn connect(credentials: &ClientCredentials, open_url: impl FnOnce(&str)) -> Result<()> {
    let tokens = google::authorize(credentials, SCOPE, &LANDING, open_url)?;
    secrets::set_calendar_client(&serde_json::to_string(credentials)?)?;
    secrets::set_calendar_tokens(&serde_json::to_string(&tokens)?)?;
    tracing::info!("connected to Google Calendar (read-only)");
    Ok(())
}

/// The client the calendar was connected with, if any. Drive backup offers to reuse it.
pub fn saved_client() -> Option<ClientCredentials> {
    let raw = secrets::calendar_client().ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

/// Renders the success page as HTML. Exists so the page can be previewed in a browser
/// without running a whole OAuth round trip.
#[doc(hidden)]
pub fn __page_for_preview() -> String {
    google::page_html(LANDING.connected, "You can close this tab and go back to Hearsay.", LANDING.foot, true)
}

/// A usable access token, refreshing it if the stored one has expired.
fn access_token() -> Result<String> {
    let raw = secrets::calendar_tokens()?
        .ok_or_else(|| anyhow!("the calendar is not connected"))?;
    let mut tokens: Tokens = serde_json::from_str(&raw)
        .context("the stored calendar tokens could not be read; reconnect the calendar")?;
    let credentials = saved_client()
        .ok_or_else(|| anyhow!("the calendar client details are missing; reconnect"))?;

    let (token, refreshed) = google::access_token(&mut tokens, &credentials, "calendar")?;
    if refreshed {
        secrets::set_calendar_tokens(&serde_json::to_string(&tokens)?)?;
    }
    Ok(token)
}

/// Events between `from` and `to` on the primary calendar.
///
/// Single events only — recurring meetings are expanded by Google so each occurrence has
/// its own concrete start and end, which is what the matching needs.
pub fn events_between(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<CalendarEvent>> {
    #[derive(Deserialize)]
    struct ListResponse {
        #[serde(default)]
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        start: Option<Stamp>,
        end: Option<Stamp>,
        #[serde(default)]
        status: Option<String>,
    }
    #[derive(Deserialize)]
    struct Stamp {
        #[serde(rename = "dateTime")]
        date_time: Option<DateTime<Utc>>,
    }

    let token = access_token()?;
    let client = google::http_client()?;
    let response = client
        .get(EVENTS_ENDPOINT)
        .bearer_auth(token)
        .query(&[
            ("timeMin", from.to_rfc3339()),
            ("timeMax", to.to_rfc3339()),
            ("singleEvents", "true".to_string()),
            ("orderBy", "startTime".to_string()),
            ("maxResults", "50".to_string()),
        ])
        .send()
        .context("could not reach Google Calendar")?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "Google Calendar returned {}. Try reconnecting in settings.",
            response.status()
        ));
    }

    let list: ListResponse = response.json().context("could not read the calendar")?;

    Ok(list
        .items
        .into_iter()
        .filter(|item| item.status.as_deref() != Some("cancelled"))
        .filter_map(|item| {
            // All-day entries have a `date` rather than a `dateTime` and are not
            // meetings; skipping them keeps "Annual leave" from claiming a recording.
            let start = item.start.and_then(|stamp| stamp.date_time)?;
            let end = item.end.and_then(|stamp| stamp.date_time)?;
            Some(CalendarEvent {
                id: item.id.unwrap_or_default(),
                title: item.summary.unwrap_or_else(|| "Untitled event".to_string()),
                start,
                end,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + minute * 60, 0).expect("valid timestamp")
    }

    fn event(id: &str, title: &str, from: i64, to: i64) -> CalendarEvent {
        CalendarEvent {
            id: id.to_string(),
            title: title.to_string(),
            start: at(from),
            end: at(to),
        }
    }

    #[test]
    fn a_recording_matches_the_meeting_it_sits_inside() {
        let events = vec![
            event("a", "Standup", 0, 15),
            event("b", "Design review", 30, 90),
        ];
        let matched = match_recording(&events, at(35), at(85)).expect("a match");
        assert_eq!(matched.title, "Design review");
    }

    /// Starting late is the normal case, not an edge case.
    #[test]
    fn joining_a_meeting_late_still_matches_it() {
        let events = vec![event("b", "Design review", 30, 90)];
        let matched = match_recording(&events, at(45), at(88)).expect("a match");
        assert_eq!(matched.id, "b");
    }

    #[test]
    fn the_meeting_with_the_greatest_overlap_wins() {
        let events = vec![
            event("a", "Standup", 0, 40),
            event("b", "Design review", 35, 90),
        ];
        // Straddles both, but sits mostly in the second.
        let matched = match_recording(&events, at(38), at(80)).expect("a match");
        assert_eq!(matched.title, "Design review");
    }

    /// A recording made outside any meeting keeps its own name.
    #[test]
    fn a_recording_outside_every_meeting_matches_nothing() {
        let events = vec![event("a", "Standup", 0, 15)];
        assert!(match_recording(&events, at(120), at(150)).is_none());
    }

    #[test]
    fn a_brief_brush_against_an_adjacent_meeting_does_not_count() {
        let events = vec![event("a", "Standup", 0, 31)];
        // A half-hour recording that clips the last 60 seconds of the previous meeting.
        assert!(
            match_recording(&events, at(30), at(60)).is_none(),
            "a one-minute overlap renamed a half-hour recording"
        );
    }

    #[test]
    fn an_empty_calendar_matches_nothing() {
        assert!(match_recording(&[], at(0), at(30)).is_none());
    }

    #[test]
    fn overlap_is_zero_for_disjoint_spans() {
        let meeting = event("a", "Standup", 0, 15);
        assert_eq!(meeting.overlap_ms(at(20), at(30)), 0);
        assert_eq!(meeting.overlap_ms(at(5), at(10)), 5 * 60 * 1000);
    }

    #[test]
    fn the_next_meeting_is_the_soonest_one_still_running_or_about_to_start() {
        let events = vec![
            event("past", "Finished", 0, 10),
            event("soon", "Starting", 20, 50),
            event("later", "Much later", 200, 260),
        ];
        let next = next_starting(&events, at(18), ChronoDuration::minutes(5)).expect("a match");
        assert_eq!(next.id, "soon");
    }

    #[test]
    fn a_meeting_already_underway_is_still_offered() {
        let events = vec![event("now", "In progress", 10, 60)];
        let next = next_starting(&events, at(25), ChronoDuration::minutes(5)).expect("a match");
        assert_eq!(next.id, "now");
    }

    #[test]
    fn a_meeting_too_far_off_is_not_offered_yet() {
        let events = vec![event("later", "Much later", 200, 260)];
        assert!(next_starting(&events, at(10), ChronoDuration::minutes(5)).is_none());
    }

    #[test]
    fn a_finished_meeting_is_never_offered() {
        let events = vec![event("past", "Finished", 0, 10)];
        assert!(next_starting(&events, at(20), ChronoDuration::minutes(5)).is_none());
    }
}
