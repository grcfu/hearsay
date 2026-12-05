//! Connecting Google Drive for backup (§11a).

use crate::state::{CommandError, CommandResult};
use hearsay_core::calendar::ClientCredentials;
use hearsay_core::drive;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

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
    let _ = app.emit("drive", serde_json::json!({ "connected": true }));
    Ok(account)
}

#[tauri::command]
pub fn disconnect_drive(app: AppHandle) -> CommandResult<()> {
    drive::disconnect()?;
    let _ = app.emit("drive", serde_json::json!({ "connected": false }));
    Ok(())
}
