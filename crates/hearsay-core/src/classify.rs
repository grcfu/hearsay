//! Deciding which Drive folder a recording's backup belongs in, and what to call it.
//!
//! The one LLM call Hearsay makes without a press per recording (§1, §8f): it runs after
//! a recording is transcribed, while Drive backup is connected and sorting is switched
//! on. It asks for two short fields and nothing else — a folder from a fixed list and a
//! title — so it costs one small answer, and a recording the model is unsure about goes
//! to `Unsorted` rather than being guessed into a folder.

use crate::db::Segment;
use crate::summary::{self, Job, Marker, RetryNotice};

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

/// Where a recording goes when nothing else fits, sorting is off, or the call fails.
pub const UNSORTED: &str = "Unsorted";

/// The folders a backup can be sorted into, with what belongs in each.
///
/// Named and numbered as the user's own Drive folders are, so the numbering keeps them in
/// this order there. The descriptions are what the model reads; the names are what it
/// must answer with.
pub const FOLDERS: &[(&str, &str)] = &[
    (
        "1 - Interviews",
        "Job interviews where the recorder is the candidate: technical, coding, \
         behavioral, case, system design, onsite rounds, and team-match calls.",
    ),
    (
        "2 - Offers & Recruiters",
        "Recruiter calls, offer calls, and follow-ups or team chats about a specific role \
         the recorder is being hired for.",
    ),
    (
        "3 - Career Advice & Prep",
        "Mock interviews and interview practice, coffee chats, and advice from friends, \
         mentors or advisors about jobs, internships, careers or courses of study.",
    ),
    (
        "4 - Info Sessions & Talks",
        "Company information sessions, panels, workshops, webinars and talks the recorder \
         attended as an audience member.",
    ),
    (
        "5 - GDG & DSC",
        "The recorder's student club (Google Developer Group / Developer Student Club): \
         core team meetings, partner and sponsor pitches, event planning, and interviews \
         of applicants to the club.",
    ),
    (
        "6 - Classes",
        "Lectures, labs, office hours, class presentations and group work for a course.",
    ),
    (
        "7 - Personal & Other",
        "Personal calls with friends or family, errands, appointments, and anything \
         that fits nowhere above.",
    ),
];

/// What the model decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// One of [`FOLDERS`]' names, or [`UNSORTED`].
    pub folder: String,
    pub title: String,
}

/// At most this many characters of title. A file name, not a sentence.
const MAX_TITLE: usize = 80;

/// The answer is two short strings. Generous anyway: a Gemini model that thinks counts
/// its thought tokens against this ceiling.
const MAX_TOKENS: u32 = 2_000;

const PROMPT: &str = "\
You file recordings for {name}, who recorded them, into folders in their Google Drive.

In the transcript, `{name}` is them and `Them` is everyone else. The transcript comes \
from automatic speech recognition, so expect mangled names and wrong homophones.

Choose exactly one folder:

{folders}
- `Unsorted`: use this when you are not confident which folder fits, or the transcript \
is too short or garbled to tell. A wrong folder is worse than Unsorted.

Then write a title that says what this recording is, specifically enough that {name} \
would recognise it without opening it. Lead with the organisation or course when there \
is one, then what happened, then the other person's name in parentheses when it is \
known — for example `Capital One Power Day - Case Study + Behavioral`, `Coffee Chat - \
David Lau (LinkedIn)`, or `MGT 2010 - Office Hours (Grades)`. At most 70 characters. No \
date: one is added. Never invent a name or organisation the transcript does not \
support.";

/// Asks the configured provider where this recording belongs.
///
/// Blocking; call it from a worker thread. Fails when there is no key or no transcript,
/// and on any provider error, which the caller treats as "leave it in Unsorted".
pub fn classify(
    segments: &[Segment],
    markers: &[(Marker, i64, i64)],
    speaker: Option<&str>,
    report: impl FnMut(RetryNotice),
) -> Result<Placement> {
    if !summary::is_available() {
        return Err(anyhow!("no API key is set, so recordings cannot be sorted"));
    }
    let speaker = summary::speaker_or_default(speaker);
    let transcript = summary::render_transcript(segments, markers, Some(speaker));
    if transcript.trim().is_empty() {
        return Err(anyhow!("there is no transcript to sort by"));
    }

    let system = system_prompt(speaker);
    let user = format!(
        "Here is the transcript.\n\n<transcript>\n{transcript}\n</transcript>"
    );
    let job = Job {
        system: &system,
        user: &user,
        schema: schema(),
        gemini_schema: gemini_schema(),
        max_tokens: MAX_TOKENS,
        task: "sort this recording",
    };

    let (text, _model) =
        summary::complete(&job, summary::Provider::current().models(), report)?;
    parse(&text)
}

fn system_prompt(speaker: &str) -> String {
    let folders: String = FOLDERS
        .iter()
        .map(|(name, what)| format!("- `{name}`: {what}\n"))
        .collect();
    PROMPT.replace("{folders}", folders.trim_end()).replace("{name}", speaker)
}

fn folder_names() -> Vec<&'static str> {
    FOLDERS
        .iter()
        .map(|(name, _)| *name)
        .chain(std::iter::once(UNSORTED))
        .collect()
}

fn schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "folder": { "type": "string", "enum": folder_names() },
            "title": { "type": "string", "description": "At most 70 characters." },
        },
        "required": ["folder", "title"],
        "additionalProperties": false,
    })
}

fn gemini_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "OBJECT",
        "properties": {
            "folder": { "type": "STRING", "enum": folder_names() },
            "title": { "type": "STRING" },
        },
        "required": ["folder", "title"],
        "propertyOrdering": ["folder", "title"],
    })
}

/// Reads the answer, refusing a folder that is not on the list.
///
/// Both providers are given the list as an enum, but an answer that slipped past it would
/// otherwise create a folder nobody asked for. Off the list means Unsorted.
fn parse(text: &str) -> Result<Placement> {
    #[derive(Deserialize)]
    struct Answer {
        folder: String,
        title: String,
    }
    let answer: Answer =
        serde_json::from_str(text.trim()).context("the sorting answer was not the expected shape")?;

    let folder = if folder_names().contains(&answer.folder.as_str()) {
        answer.folder
    } else {
        UNSORTED.to_string()
    };
    let title: String = answer.title.trim().chars().take(MAX_TITLE).collect();
    if title.trim().is_empty() {
        return Err(anyhow!("the sorting answer had no title"));
    }
    Ok(Placement {
        folder,
        title: title.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_folder_and_a_title() {
        let placement =
            parse(r#"{"folder":"1 - Interviews","title":"Google - Interview 1 (Junkai)"}"#)
                .expect("parses");
        assert_eq!(placement.folder, "1 - Interviews");
        assert_eq!(placement.title, "Google - Interview 1 (Junkai)");
    }

    /// A folder that is not on the list must never become a new folder in someone's
    /// Drive.
    #[test]
    fn a_folder_off_the_list_goes_to_unsorted() {
        let placement = parse(r#"{"folder":"Misc","title":"Something"}"#).expect("parses");
        assert_eq!(placement.folder, UNSORTED);
    }

    #[test]
    fn unsorted_is_an_answer_in_its_own_right() {
        let placement = parse(r#"{"folder":"Unsorted","title":"Short call"}"#).expect("parses");
        assert_eq!(placement.folder, UNSORTED);
    }

    #[test]
    fn a_long_title_is_cut_and_an_empty_one_refused() {
        let long = "x".repeat(200);
        let placement = parse(&format!(r#"{{"folder":"6 - Classes","title":"{long}"}}"#))
            .expect("parses");
        assert_eq!(placement.title.chars().count(), MAX_TITLE);
        assert!(parse(r#"{"folder":"6 - Classes","title":"  "}"#).is_err());
    }

    #[test]
    fn the_prompt_lists_every_folder_and_names_the_recorder() {
        let prompt = system_prompt("Grace");
        for (name, _) in FOLDERS {
            assert!(prompt.contains(name), "{name} missing");
        }
        assert!(prompt.contains("`Unsorted`"));
        assert!(prompt.contains("Grace"));
        assert!(!prompt.contains("{name}") && !prompt.contains("{folders}"));
    }

    #[test]
    fn both_schemas_offer_the_same_folders() {
        let names = folder_names();
        assert_eq!(schema()["properties"]["folder"]["enum"], serde_json::json!(names));
        assert_eq!(gemini_schema()["properties"]["folder"]["enum"], serde_json::json!(names));
        assert_eq!(names.last(), Some(&UNSORTED));
    }
}
