//! The thread that sends finished recordings to Google Drive (§8f).
//!
//! One thread for the life of the app, so two passes never upload the same recording.
//! It sleeps until nudged — a transcription finished, Drive was connected — or for ten
//! minutes, which is how a backup that failed while offline gets retried without the
//! user doing anything.

use crate::commands::summary::SPEAKER_NAME_KEY;
use hearsay_core::{backup, drive, Database};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const IDLE: Duration = Duration::from_secs(10 * 60);

static NUDGED: Mutex<bool> = Mutex::new(false);
static WAKE: Condvar = Condvar::new();

/// Asks the worker to look for something to back up now rather than at its next pass.
pub fn nudge() {
    if let Ok(mut nudged) = NUDGED.lock() {
        *nudged = true;
        WAKE.notify_all();
    }
}

pub fn spawn(app: AppHandle, db: Arc<Database>) {
    std::thread::Builder::new()
        .name("hearsay-backup".into())
        .spawn(move || {
            let mut prepared = false;
            loop {
                if drive::is_connected() {
                    // Once per run, and again after a failure: the folders are not needed for
                    // anything to back up, so this never holds a pass back.
                    if !prepared {
                        match backup::prepare_folders(&db) {
                            Ok(()) => prepared = true,
                            Err(error) => {
                                tracing::warn!("could not prepare the backup folders: {error:#}")
                            }
                        }
                    }
                    pass(&app, &db);
                }
                let Ok(nudged) = NUDGED.lock() else { return };
                let Ok((mut nudged, _)) = WAKE.wait_timeout_while(nudged, IDLE, |nudged| !*nudged)
                else {
                    return;
                };
                *nudged = false;
            }
        })
        .map(|_| ())
        .unwrap_or_else(|error| tracing::error!("could not start the backup thread: {error}"));
}

/// Backs up everything pending, one recording at a time, oldest first.
fn pass(app: &AppHandle, db: &Database) {
    let ids = match backup::pending(db) {
        Ok(ids) => ids,
        Err(error) => {
            tracing::error!("could not list recordings to back up: {error:#}");
            return;
        }
    };
    let speaker = db.preference(SPEAKER_NAME_KEY).ok().flatten();

    for event_id in ids {
        let _ = app.emit(
            "backup",
            serde_json::json!({ "event_id": event_id, "stage": "started" }),
        );
        match backup::back_up(db, event_id, speaker.as_deref()) {
            Ok(done) => {
                tracing::info!(
                    "backed up recording {event_id} to {}/{}",
                    backup::ROOT,
                    done.folder
                );
                let _ = app.emit(
                    "backup",
                    serde_json::json!({ "event_id": event_id, "stage": "done", "folder": done.folder }),
                );
            }
            Err(error) => {
                tracing::warn!("could not back up recording {event_id}: {error:#}");
                let _ = app.emit(
                    "backup",
                    serde_json::json!({
                        "event_id": event_id, "stage": "failed", "message": format!("{error:#}"),
                    }),
                );
                // Signed out or offline: the rest would fail the same way. The next pass
                // retries them all.
                if !drive::is_connected() || backup::is_offline(&error) {
                    return;
                }
            }
        }
    }
}
