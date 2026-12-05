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

// -- files ---------------------------------------------------------------------------

const FILES_ENDPOINT: &str = "https://www.googleapis.com/drive/v3/files";
const UPLOAD_ENDPOINT: &str = "https://www.googleapis.com/upload/drive/v3/files";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// What every file request asks Drive to send back.
const FILE_FIELDS: &str = "id,name,size,sha256Checksum,trashed,parents";

/// How long one upload may take. An hour of audio is around 43 MB once compressed, and a
/// slow connection must not be cut off partway through it; the ordinary 30-second
/// request timeout would be.
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// A file as Drive describes it.
#[derive(Debug, Clone, Deserialize)]
pub struct DriveFile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Bytes, as a decimal string — Drive sends a 64-bit number as text.
    #[serde(default)]
    pub size: Option<String>,
    /// Drive's own SHA-256 of what it stored, in hex.
    #[serde(default, rename = "sha256Checksum")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub trashed: bool,
    #[serde(default)]
    pub parents: Vec<String>,
}

impl DriveFile {
    /// Where the user can open it in a browser.
    pub fn link(&self) -> String {
        link_for(&self.id)
    }
}

/// The browser address of a Drive file or folder.
pub fn link_for(id: &str) -> String {
    format!("https://drive.google.com/open?id={id}")
}

/// A Drive query string literal. Names are free text; a quote or backslash in one would
/// otherwise end the literal early.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Refuses a response that is not a success, naming the status but never echoing the
/// body, which can quote the request back.
fn checked(response: reqwest::blocking::Response, what: &str) -> Result<reqwest::blocking::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(anyhow!(
            "Google Drive no longer accepts Hearsay's sign-in ({status}) while trying to \
             {what}. Reconnect Google Drive in Settings."
        ));
    }
    Err(anyhow!("Google Drive returned {status} while trying to {what}"))
}

/// A file's current state, or `None` when Drive no longer has it for Hearsay — deleted
/// for good, or never one Hearsay could see.
pub fn file(token: &str, id: &str) -> Result<Option<DriveFile>> {
    let response = google::http_client()?
        .get(format!("{FILES_ENDPOINT}/{id}"))
        .bearer_auth(token)
        .query(&[("fields", FILE_FIELDS)])
        .send()
        .context("could not reach Google Drive")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let found: DriveFile = checked(response, "look up a backup")?
        .json()
        .context("could not read Google Drive's answer")?;
    Ok(Some(found))
}

/// The id of a folder called `name` inside `parent` (or at the top of My Drive), making
/// it if Hearsay has not made one already.
///
/// Under `drive.file` the search only ever sees folders Hearsay made itself, so a folder
/// of the same name the user made by hand is never adopted — or touched.
pub fn folder(token: &str, name: &str, parent: Option<&str>) -> Result<String> {
    #[derive(Deserialize)]
    struct List {
        #[serde(default)]
        files: Vec<DriveFile>,
    }

    let parent_id = parent.unwrap_or("root");
    let query = format!(
        "name = {} and mimeType = {} and {} in parents and trashed = false",
        quoted(name),
        quoted(FOLDER_MIME),
        quoted(parent_id)
    );
    let found: List = checked(
        google::http_client()?
            .get(FILES_ENDPOINT)
            .bearer_auth(token)
            .query(&[("q", query.as_str()), ("fields", "files(id,name)"), ("pageSize", "10")])
            .send()
            .context("could not reach Google Drive")?,
        "find a backup folder",
    )?
    .json()
    .context("could not read Google Drive's answer")?;

    if let Some(existing) = found.files.into_iter().next() {
        return Ok(existing.id);
    }

    let created: DriveFile = checked(
        google::http_client()?
            .post(FILES_ENDPOINT)
            .bearer_auth(token)
            .query(&[("fields", "id")])
            .json(&serde_json::json!({
                "name": name,
                "mimeType": FOLDER_MIME,
                "parents": [parent_id],
            }))
            .send()
            .context("could not reach Google Drive")?,
        "make a backup folder",
    )?
    .json()
    .context("could not read Google Drive's answer")?;
    Ok(created.id)
}

/// Uploads `body` as a new file called `name` in `parent`, and returns what Drive stored.
///
/// A resumable session, sent in one piece: the simple upload Drive also offers is meant
/// for files under 5 MB, and an hour of audio is several times that.
pub fn upload(
    token: &str,
    name: &str,
    mime: &str,
    parent: &str,
    body: Vec<u8>,
) -> Result<DriveFile> {
    let client = reqwest::blocking::Client::builder()
        .timeout(UPLOAD_TIMEOUT)
        .build()
        .context("could not build the HTTP client")?;

    let started = checked(
        client
            .post(UPLOAD_ENDPOINT)
            .bearer_auth(token)
            .query(&[("uploadType", "resumable"), ("fields", FILE_FIELDS)])
            .header("X-Upload-Content-Type", mime)
            .header("X-Upload-Content-Length", body.len().to_string())
            .json(&serde_json::json!({ "name": name, "parents": [parent] }))
            .send()
            .context("could not reach Google Drive")?,
        "start an upload",
    )?;
    let session = started
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| anyhow!("Google Drive did not say where to send the upload"))?
        .to_string();

    let stored: DriveFile = checked(
        client
            .put(session)
            .header(reqwest::header::CONTENT_TYPE, mime)
            .body(body)
            .send()
            .context("the upload to Google Drive was interrupted")?,
        "upload a backup",
    )?
    .json()
    .context("could not read Google Drive's answer")?;
    Ok(stored)
}

/// Renames a file and, when `from` and `to` differ, moves it between folders.
pub fn move_file(token: &str, id: &str, name: &str, from: &str, to: &str) -> Result<()> {
    let mut query = vec![("fields", "id".to_string())];
    if from != to {
        query.push(("addParents", to.to_string()));
        query.push(("removeParents", from.to_string()));
    }
    checked(
        google::http_client()?
            .patch(format!("{FILES_ENDPOINT}/{id}"))
            .bearer_auth(token)
            .query(&query)
            .json(&serde_json::json!({ "name": name }))
            .send()
            .context("could not reach Google Drive")?,
        "move a backup",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_end_the_query_literal_early() {
        assert_eq!(quoted("Grace's notes"), r"'Grace\'s notes'");
        assert_eq!(quoted(r"a\b"), r"'a\\b'");
    }

    #[test]
    fn a_stored_file_reads_with_or_without_optional_fields() {
        let full: DriveFile = serde_json::from_str(
            r#"{"id":"abc","name":"x.m4a","size":"123","sha256Checksum":"ff","trashed":false,"parents":["p"]}"#,
        )
        .expect("reads");
        assert_eq!(full.sha256.as_deref(), Some("ff"));
        assert_eq!(full.parents, vec!["p".to_string()]);
        let bare: DriveFile = serde_json::from_str(r#"{"id":"abc"}"#).expect("reads");
        assert!(bare.sha256.is_none() && !bare.trashed);
        assert_eq!(bare.link(), "https://drive.google.com/open?id=abc");
    }
}
