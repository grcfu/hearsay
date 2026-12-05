//! Google Drive, for backing recordings up (§11a).
//!
//! **The third thing in Hearsay that talks to a network**, after summaries and the
//! calendar, and the only one that sends audio anywhere. `CLAUDE.md` §1 names it as an
//! exception, and it is written to keep that exception as small as possible:
//!
//! - Off unless the user connects it, and disconnectable at any time.
//! - **`drive.file` scope.** Hearsay can see and change only the files it created itself.
//!   It cannot list, read, or touch anything else in the user's Drive.
//! - The user's own OAuth client and their own Google account. Tokens live in the
//!   Keychain beside the calendar's, as a grant of their own.
//!
//! This module is the connection only. What is uploaded, and when, is the backup's
//! business.

use crate::google::{self, ClientCredentials, Landing, Tokens};
use crate::secrets;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

/// Files this app created, and nothing else.
const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// Asks who the grant belongs to. `drive.file` allows it.
const ABOUT_ENDPOINT: &str = "https://www.googleapis.com/drive/v3/about?fields=user(emailAddress)";

const LANDING: Landing = Landing {
    connected: "Google Drive is connected",
    foot: "Hearsay can see <strong>only the files it creates</strong> — nothing else \
           in your Drive.",
};

/// Whether Drive is connected.
pub fn is_connected() -> bool {
    secrets::drive_tokens().ok().flatten().is_some()
}

/// The Google account Drive is connected to, as recorded when it was connected.
pub fn account() -> Option<String> {
    let raw = secrets::drive_tokens().ok().flatten()?;
    serde_json::from_str::<Tokens>(&raw).ok()?.account
}

/// A client to connect with when the user has not typed one: Drive's own if it was
/// connected before, else the calendar's. Both are the user's Google Cloud project, and a
/// client grants nothing by itself — each connection still asks for its own scope.
pub fn saved_client() -> Option<ClientCredentials> {
    secrets::drive_client()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .or_else(crate::calendar::saved_client)
}

/// Runs the full sign-in, blocking until the user finishes or the timeout expires, and
/// returns the account it connected.
pub fn connect(credentials: &ClientCredentials, open_url: impl FnOnce(&str)) -> Result<String> {
    let mut tokens = google::authorize(credentials, SCOPE, &LANDING, open_url)?;
    let token = tokens
        .access_token
        .clone()
        .ok_or_else(|| anyhow!("Google did not return an access token"))?;

    // Asked now rather than on every status check, so opening Settings never touches the
    // network. The first real request also proves the Drive API is enabled in the
    // project — the commonest reason this fails, and better found here than at the
    // first backup.
    let account = who_is(&token)?;
    tokens.account = Some(account.clone());

    secrets::set_drive_client(&serde_json::to_string(credentials)?)?;
    secrets::set_drive_tokens(&serde_json::to_string(&tokens)?)?;
    tracing::info!("connected to Google Drive (files Hearsay creates only)");
    Ok(account)
}

/// Forgets the connection. Google keeps its own record of the grant, so the user revokes
/// it there to remove it entirely.
pub fn disconnect() -> Result<()> {
    secrets::clear_drive_tokens()?;
    secrets::clear_drive_client()?;
    Ok(())
}

/// A usable access token, refreshing it if the stored one has expired.
pub fn access_token() -> Result<String> {
    let raw = secrets::drive_tokens()?.ok_or_else(|| anyhow!("Google Drive is not connected"))?;
    let mut tokens: Tokens = serde_json::from_str(&raw)
        .context("the stored Drive tokens could not be read; reconnect Google Drive")?;
    let credentials: ClientCredentials = secrets::drive_client()?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| anyhow!("the Drive client details are missing; reconnect"))?;

    let (token, refreshed) = google::access_token(&mut tokens, &credentials, "Google Drive")?;
    if refreshed {
        secrets::set_drive_tokens(&serde_json::to_string(&tokens)?)?;
    }
    Ok(token)
}

/// The email address of the account an access token belongs to.
fn who_is(token: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct About {
        user: User,
    }
    #[derive(Deserialize)]
    struct User {
        #[serde(rename = "emailAddress")]
        email_address: String,
    }

    let response = google::http_client()?
        .get(ABOUT_ENDPOINT)
        .bearer_auth(token)
        .send()
        .context("could not reach Google Drive")?;

    let status = response.status();
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "Google Drive refused the request (403). The usual cause is that the Google \
             Drive API is not enabled in your Google Cloud project — enable it, then \
             connect again."
        ));
    }
    if !status.is_success() {
        return Err(anyhow!("Google Drive returned {status}"));
    }

    let about: About = response.json().context("could not read Google Drive's answer")?;
    Ok(about.user.email_address)
}
