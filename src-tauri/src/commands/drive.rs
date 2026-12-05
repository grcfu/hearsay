//! Connecting Google Drive for backup (§11a).

use crate::state::{AppState, CommandError, CommandResult};
use hearsay_core::calendar::ClientCredentials;
use hearsay_core::{backup, drive};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

#[derive(Debug, Serialize)]
pub struct DriveStatus {
    pub connected: bool,
    /// The Google account it is connected to, so the user can see it is the right one.
    pub account: Option<String>,
    /// Whether a client is already on file — Drive's own or the calendar's — so the user
    /// can connect without pasting one again.
    pub has_saved_client: bool,
}

/// Reads the Keychain only. Never touches the network, so Settings opens instantly.
#[tauri::command]
pub fn drive_status() -> CommandResult<DriveStatus> {
    let connected = drive::is_connected();
    Ok(DriveStatus {
        connected,
        account: if connected { drive::account() } else { None },
        has_saved_client: drive::saved_client().is_some(),
    })
}

/// Signs in to Google for Drive. Blocks until the browser flow finishes or times out.
///
/// Empty fields mean "use the client already on file", which is how the calendar's client
/// is reused without the secret ever being sent to the frontend.
#[tauri::command]
pub fn connect_drive(
    app: AppHandle,
    state: State<'_, AppState>,
    client_id: String,
    client_secret: String,
) -> CommandResult<String> {
    let (client_id, client_secret) = (client_id.trim(), client_secret.trim());
    let credentials = if client_id.is_empty() && client_secret.is_empty() {
        drive::saved_client().ok_or_else(|| CommandError {
            message: "there is no Google client on file yet — paste a client ID and secret"
                .to_string(),
        })?
    } else if client_id.is_empty() || client_secret.is_empty() {
        return Err(CommandError {
            message: "both the client ID and client secret are needed".to_string(),
        });
    } else {
        ClientCredentials {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
        }
    };

    let account = drive::connect(&credentials, |url| {
        if let Err(error) = tauri_plugin_opener::open_url(url, None::<&str>) {
            tracing::error!("could not open the browser for sign-in: {error}");
        }
    })?;
    // Backups cover what is recorded from here on. What came before was there before the
    // user asked for backups, and may already have been copied by hand.
    backup::start_from_now(&state.db)?;
    crate::backup::nudge();
    let _ = app.emit("drive", serde_json::json!({ "connected": true }));
    Ok(account)
}

#[tauri::command]
pub fn disconnect_drive(app: AppHandle) -> CommandResult<()> {
    drive::disconnect()?;
    let _ = app.emit("drive", serde_json::json!({ "connected": false }));
    Ok(())
}

/// Where one recording's backup stands, for the detail pane.
#[derive(Debug, Serialize)]
pub struct BackupStatus {
    /// `Hearsay Backups/<folder>`, as the user sees it in Drive.
    pub folder: String,
    pub name: String,
    pub backed_up_at: Option<String>,
    pub last_error: Option<String>,
    /// The Drive folder the files are in, to open in a browser.
    pub link: Option<String>,
    pub has_audio: bool,
}

/// `None` when this recording has no backup and none has been attempted.
#[tauri::command]
pub fn backup_status(state: State<'_, AppState>, event_id: i64) -> CommandResult<Option<BackupStatus>> {
    let Some(row) = state.db.backup(event_id)? else {
        return Ok(None);
    };
    Ok(Some(BackupStatus {
        folder: format!("{}/{}", backup::ROOT, row.folder),
        name: row.name,
        backed_up_at: row.backed_up_at.map(|at| at.to_rfc3339()),
        last_error: row.last_error,
        link: backup::folder_link(&state.db, &row.folder),
        has_audio: row.audio_file_id.is_some(),
    }))
}

#[tauri::command]
pub fn backup_auto_sort(state: State<'_, AppState>) -> CommandResult<bool> {
    Ok(backup::auto_sort(&state.db))
}

#[tauri::command]
pub fn set_backup_auto_sort(state: State<'_, AppState>, on: bool) -> CommandResult<()> {
    state
        .db
        .set_preference(backup::AUTO_SORT_KEY, if on { "on" } else { "off" })?;
    Ok(())
}

/// Tries every unfinished backup again now, rather than at the next ten-minute pass.
#[tauri::command]
pub fn retry_backups() {
    crate::backup::nudge();
}

/// One row of the "Free up space" screen.
#[derive(Debug, Serialize)]
pub struct FreeableAudio {
    pub event_id: i64,
    pub title: String,
    pub started_at: String,
    pub bytes: u64,
    pub folder: String,
    pub backed_up_at: Option<String>,
}

/// Recordings whose audio is backed up and still on this machine. No network: listing is
/// not deleting, and [`free_up_space`] checks Drive again before anything goes.
#[tauri::command]
pub fn freeable_audio(state: State<'_, AppState>) -> CommandResult<Vec<FreeableAudio>> {
    Ok(backup::freeable(&state.db)?
        .into_iter()
        .map(|item| FreeableAudio {
            event_id: item.event.id,
            title: item.event.display_title().to_string(),
            started_at: item.event.started_at.to_rfc3339(),
            bytes: item.bytes,
            folder: format!("{}/{}", backup::ROOT, item.backup.folder),
            backed_up_at: item.backup.backed_up_at.map(|at| at.to_rfc3339()),
        })
        .collect())
}

#[derive(Debug, Serialize)]
pub struct Skipped {
    pub event_id: i64,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct FreedSpace {
    pub deleted: Vec<i64>,
    pub bytes: u64,
    /// Recordings that were chosen and kept, with why. Never silently dropped.
    pub skipped: Vec<Skipped>,
}

/// Deletes the audio of exactly the recordings the user ticked, each only after Drive
/// confirms it holds the same file. Transcripts and summaries stay.
///
/// Off the main thread: each recording is a round trip to Google and a hash of the file.
#[tauri::command(async)]
pub fn free_up_space(state: State<'_, AppState>, event_ids: Vec<i64>) -> CommandResult<FreedSpace> {
    let mut freed = FreedSpace { deleted: Vec::new(), bytes: 0, skipped: Vec::new() };
    for event_id in event_ids {
        if let Err(error) = backup::confirm_audio_in_drive(&state.db, event_id) {
            freed.skipped.push(Skipped { event_id, reason: format!("{error:#}") });
            continue;
        }
        match super::events::remove_audio(&state, event_id) {
            Ok(reclaimed) => {
                freed.deleted.push(event_id);
                freed.bytes += reclaimed.bytes;
            }
            Err(error) => freed.skipped.push(Skipped { event_id, reason: error.message }),
        }
    }
    Ok(freed)
}
