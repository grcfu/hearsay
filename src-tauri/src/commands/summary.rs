//! Generating and regenerating summaries.
//!
//! Runs on a worker thread and reports through the `summary` event, because a long
//! meeting can take a minute or more and the window must stay responsive. Summaries are
//! derived: regenerating one never touches the transcript or the audio.

use crate::state::{AppState, CommandError, CommandResult};
use hearsay_core::summary::{self, Provider, Section};
use hearsay_core::Database;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

/// Preference key holding what the summary should call the person recording.
pub const SPEAKER_NAME_KEY: &str = "speaker_name";

/// Preference key holding the sections ticked last time, as a comma-separated list of
/// [`Section::id`]s.
///
/// Remembered rather than reset per recording, because it is a preference about how
/// someone likes their summaries and not a safety control — §4's rule that the recording
/// mode is never persisted exists because a persisted mode could open the microphone
/// nobody asked for, and a ticked checkbox cannot do anything of the kind.
pub const SUMMARY_SECTIONS_KEY: &str = "summary_sections";

/// Reads the stored selection, falling back to the defaults.
///
/// An id that no longer exists is dropped rather than failing the read: a section
/// removed in a later version would otherwise make every summary unreachable until the
/// preference was cleared by hand.
pub fn stored_sections(db: &Database) -> anyhow::Result<Vec<Section>> {
    let Some(stored) = db.preference(SUMMARY_SECTIONS_KEY)? else {
        return Ok(Section::defaults());
    };

    let chosen: Vec<Section> = stored
        .split(',')
        .filter_map(|id| Section::ALL.iter().copied().find(|s| s.id() == id.trim()))
        .collect();

    Ok(if chosen.is_empty() {
        Section::defaults()
    } else {
        chosen
    })
}

/// One section as the Summary tab needs it: what to label the checkbox, what to say
/// under it, and whether it produces the app's opinion rather than a record.
#[derive(Debug, serde::Serialize)]
pub struct SectionChoice {
    pub id: String,
    pub label: String,
    pub description: String,
    pub is_opinion: bool,
    pub selected: bool,
}

/// The sections on offer, with the ones ticked last time already marked.
///
/// The catalogue lives in `hearsay-core` beside the wording it stands for, so adding a
/// section is one change in one file rather than a label here and a paragraph there
/// that can drift apart.
#[tauri::command]
pub fn summary_sections(state: State<'_, AppState>) -> CommandResult<Vec<SectionChoice>> {
    let selected = stored_sections(&state.db)?;
    Ok(Section::ALL
        .iter()
        .map(|section| SectionChoice {
            id: section.id().to_string(),
            label: section.label().to_string(),
            description: section.description().to_string(),
            is_opinion: section.is_opinion(),
            selected: selected.contains(section),
        })
        .collect())
}

/// Starts summary generation for an event.
///
/// Returns as soon as the work is queued. Progress and the result arrive as `summary`
/// events so the UI can show them without blocking.
#[tauri::command]
pub fn generate_summary(
    app: AppHandle,
    state: State<'_, AppState>,
    event_id: i64,
    // The ticked sections. `None` means the caller did not say, and the stored selection
    // is used — not the same as an empty list, where the caller said "none" and there is
    // nothing to write.
    sections: Option<Vec<Section>>,
) -> CommandResult<()> {
    if !summary::is_available() {
        return Err(CommandError {
            message: "no Anthropic API key is set. Add one in settings — recording, \
                      transcription and search all work without it."
                .to_string(),
        });
    }

    let segments = state.db.segments(event_id)?;
    if segments.is_empty() {
        return Err(CommandError {
            message: "this recording has no transcript yet. Summaries are written from \
                      the transcript, so there is nothing to summarise."
                .to_string(),
        });
    }

    let sections = match sections {
        Some(chosen) if chosen.is_empty() => {
            return Err(CommandError {
                message: "choose at least one section to include before generating a \
                          summary."
                    .to_string(),
            })
        }
        Some(chosen) => chosen,
        None => stored_sections(&state.db)?,
    };

    // Remembered before the work starts, so the tab comes back to the same ticks even if
    // the provider is down and the summary never arrives.
    state.db.set_preference(
        SUMMARY_SECTIONS_KEY,
        &sections
            .iter()
            .map(|section| section.id())
            .collect::<Vec<_>>()
            .join(","),
    )?;

    let db = state.db.clone();
    std::thread::Builder::new()
        .name(format!("hearsay-summary-{event_id}"))
        .spawn(move || run(&app, &db, event_id, sections))
        .map(|_| ())
        .map_err(|error| CommandError {
            message: format!("could not start summary generation: {error}"),
        })
}

fn run(app: &AppHandle, db: &Arc<Database>, event_id: i64, sections: Vec<Section>) {
    let _ = app.emit(
        "summary",
        serde_json::json!({ "event_id": event_id, "stage": "started" }),
    );

    let outcome = (|| -> anyhow::Result<()> {
        let segments = db.segments(event_id)?;
        // Every stretch with no speech in it, and why. A recording whose mode changed
        // has stretches with no microphone at all, and the model must not read those as
        // the user choosing to go quiet.
        let markers = summary::markers(&db.mute_spans(event_id)?, &db.capture_spans(event_id)?);

        // Each provider names its own models; the caller does not choose one. A list,
        // not a name: Gemini sheds load on a newly released model for weeks, so the
        // first that answers is used and recorded.
        let models = Provider::current().models();
        // The name the summary should call the recorder by. Unset simply means "You".
        let speaker = db.preference(SPEAKER_NAME_KEY)?;
        // A busy provider is waited out rather than reported (§8a), and that wait is
        // now as long as the provider asks for — long enough that a spinner with
        // nothing behind it reads as a hang. Say what is happening instead.
        let done = summary::summarize(
            &segments,
            &markers,
            models,
            speaker.as_deref(),
            &sections,
            |notice| {
                let _ = app.emit(
                    "summary",
                    serde_json::json!({
                        "event_id": event_id,
                        "stage": "waiting",
                        "attempt": notice.attempt,
                        "of": notice.of,
                        "seconds": notice.waiting.as_secs(),
                        "message": notice.busy.to_string(),
                    }),
                );
            },
        )?;
        // The model that answered, not the one asked first — they differ whenever the
        // first choice was out of capacity.
        db.set_summary(
            event_id,
            &done.summary.to_markdown(speaker.as_deref(), &sections),
            Some(done.summary.title.as_str()),
            done.model,
        )?;
        Ok(())
    })();

    match outcome {
        Ok(()) => {
            let _ = app.emit(
                "summary",
                serde_json::json!({ "event_id": event_id, "stage": "done" }),
            );
        }
        Err(error) => {
            tracing::error!("summary for {event_id} failed: {error:#}");
            let _ = app.emit(
                "summary",
                serde_json::json!({
                    "event_id": event_id,
                    "stage": "failed",
                    // The chain, not just the outermost message — "could not reach the
                    // Anthropic API: dns error" is actionable, "could not reach" is not.
                    "message": format!("{error:#}"),
                }),
            );
        }
    }
}
