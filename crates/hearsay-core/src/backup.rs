//! Backing a recording up to the user's Google Drive. §8f.
//!
//! A finished, transcribed recording is sent to `Hearsay Backups/<folder>/` in the
//! user's own Drive as two files sharing one name: the transcript as markdown, and the
//! audio as it is stored here (an `.m4a` once compressed, §8e).
//!
//! **Nothing counts as backed up until Drive has said what it stored and that matches
//! what was sent.** Each upload is checked against Drive's own SHA-256 of the bytes it
//! kept, and `backed_up_at` is written only after every file passed. That is the line the
//! "Free up space" screen trusts when it offers to delete audio from this machine, so it
//! cannot be drawn on the strength of a request having returned 200.
//!
//! The folder is decided once, before anything is uploaded, so files land where they
//! belong rather than being moved after: by the model when sorting is on and a key is
//! set (`classify`), otherwise `Unsorted`.

use crate::classify::{self, Placement, UNSORTED};
use crate::db::{Backup, Database, Event};
use crate::drive;
use crate::summary;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

/// The folder at the top of My Drive that every backup goes under.
pub const ROOT: &str = "Hearsay Backups";

/// Preference: `off` turns sorting off. Anything else, or nothing, leaves it on.
pub const AUTO_SORT_KEY: &str = "backup_auto_sort";

/// Preference: when Drive was first connected, as RFC 3339. Recordings that started
/// before it are not backed up — they were there before the user asked for backups, and
/// may already have been copied somewhere by hand.
pub const SINCE_KEY: &str = "backup_since";

/// Preference: the Drive ids of the folders Hearsay made, by name, so each backup does
/// not have to search for them. A cached id is checked before it is trusted.
const FOLDER_IDS_KEY: &str = "backup_folder_ids";

/// Whether the model should choose a backup's folder and name.
pub fn auto_sort(db: &Database) -> bool {
    !matches!(db.preference(AUTO_SORT_KEY), Ok(Some(value)) if value == "off")
}

/// Records when backups began, the first time Drive is connected. Reconnecting later
/// does not move it, so nothing recorded in between is skipped.
pub fn start_from_now(db: &Database) -> Result<()> {
    if db.preference(SINCE_KEY)?.is_none() {
        db.set_preference(SINCE_KEY, &Utc::now().to_rfc3339())?;
    }
    Ok(())
}

fn since(db: &Database) -> Option<DateTime<Utc>> {
    let raw = db.preference(SINCE_KEY).ok()??;
    DateTime::parse_from_rfc3339(&raw).ok().map(|at| at.with_timezone(&Utc))
}

/// Whether a recording is one backups should cover and is ready to be sent.
///
/// Finished, transcribed, and started after backups began. A recording still held as a
/// WAV is waited on — compression replaces it moments after transcription (§8e), and
/// sending the WAV would upload sixteen times the bytes for a file about to be deleted.
fn ready(event: &Event, since: DateTime<Utc>) -> bool {
    event.ended_at.is_some()
        && event.transcribed_at.is_some()
        && event.started_at >= since
        && event
            .audio_path
            .as_deref()
            .is_none_or(|path| crate::compress::is_compressed(Path::new(path)))
}

/// Recordings with a backup still to finish, oldest first. Empty until Drive has been
/// connected.
pub fn pending(db: &Database) -> Result<Vec<i64>> {
    let Some(since) = since(db) else {
        return Ok(Vec::new());
    };
    let done: Vec<i64> = db
        .backups()?
        .into_iter()
        .filter(|backup| backup.backed_up_at.is_some())
        .map(|backup| backup.event_id)
        .collect();

    let mut ids: Vec<(DateTime<Utc>, i64)> = db
        .events()?
        .into_iter()
        .filter(|event| ready(event, since) && !done.contains(&event.id))
        .map(|event| (event.started_at, event.id))
        .collect();
    ids.sort();
    Ok(ids.into_iter().map(|(_, id)| id).collect())
}

/// Takes one recording's backup as far as it will go, recording the outcome either way.
///
/// Returns the backup as it now stands. An error has already been written to the row,
/// for the detail pane to show and the next pass to retry.
pub fn back_up(db: &Database, event_id: i64, speaker: Option<&str>) -> Result<Backup> {
    let event = db
        .event(event_id)?
        .ok_or_else(|| anyhow!("no recording with id {event_id}"))?;

    let mut backup = match db.backup(event_id)? {
        Some(existing) => existing,
        None => {
            let backup = placed(db, &event, speaker);
            db.save_backup(&backup)?;
            backup
        }
    };

    backup.last_attempt_at = Some(Utc::now());
    match send(db, &event, &mut backup, speaker) {
        Ok(()) => {
            backup.backed_up_at = Some(Utc::now());
            backup.last_error = None;
            db.save_backup(&backup)?;
            Ok(backup)
        }
        Err(error) => {
            backup.last_error = Some(format!("{error:#}"));
            db.save_backup(&backup)?;
            Err(error)
        }
    }
}

/// Decides a new backup's folder and name.
///
/// Never fails: a recording the model cannot place, or that cannot be sent to the model,
/// goes to Unsorted under its own title. A backup that waited on sorting would be no
/// backup at all while the provider was down.
fn placed(db: &Database, event: &Event, speaker: Option<&str>) -> Backup {
    let fallback = Placement {
        folder: UNSORTED.to_string(),
        title: event.display_title().to_string(),
    };

    let placement = if auto_sort(db) && summary::is_available() {
        let sorted = db.segments(event.id).and_then(|segments| {
            let markers = summary::markers(&db.mute_spans(event.id)?, &db.capture_spans(event.id)?);
            classify::classify(&segments, &markers, speaker, summary::ignore_retries)
        });
        match sorted {
            Ok(placement) => placement,
            Err(error) => {
                tracing::warn!("could not sort recording {} for backup: {error:#}", event.id);
                fallback
            }
        }
    } else {
        fallback
    };

    Backup {
        event_id: event.id,
        folder: placement.folder,
        name: file_name(event, &placement.title),
        transcript_file_id: None,
        audio_file_id: None,
        backed_up_at: None,
        sorted_at: Some(Utc::now()),
        last_error: None,
        last_attempt_at: None,
    }
}

/// `2026-12-04 - Apple - Project Deep Dive (Netra) (#151)`.
///
/// The date is local, because it is the day the user remembers the meeting by. The id
/// keeps two meetings with the same title on the same day from colliding.
pub fn file_name(event: &Event, title: &str) -> String {
    let date = event.started_at.with_timezone(&Local).format("%Y-%m-%d");
    let cleaned = crate::export::sanitize(title);
    let title = if cleaned.is_empty() { "Recording".to_string() } else { cleaned };
    format!("{date} - {title} (#{})", event.id)
}

/// A recording whose audio is on this machine and also, by its backup record, in Drive.
#[derive(Debug, Clone)]
pub struct Freeable {
    pub event: Event,
    pub backup: Backup,
    pub bytes: u64,
}

/// Recordings the "Free up space" screen may offer, largest first. Reads the database and
/// the disk only: being listed here is not enough to be deleted — [`confirm_audio_in_drive`]
/// is asked again, against Drive itself, at the moment of deletion.
pub fn freeable(db: &Database) -> Result<Vec<Freeable>> {
    let backups: HashMap<i64, Backup> = db
        .backups()?
        .into_iter()
        .filter(|backup| backup.backed_up_at.is_some() && backup.audio_file_id.is_some())
        .map(|backup| (backup.event_id, backup))
        .collect();
    let mut out: Vec<Freeable> = db
        .events()?
        .into_iter()
        .filter(|event| !event.audio_was_deleted())
        .filter_map(|event| {
            let backup = backups.get(&event.id)?.clone();
            let bytes = crate::storage::audio_bytes(event.audio_path.as_deref())?;
            Some(Freeable { event, backup, bytes })
        })
        .collect();
    out.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    Ok(out)
}

/// Checks, against Drive now, that this recording's audio there is the file on disk.
///
/// The last thing asked before audio is deleted from this machine. The backup record says
/// it was uploaded; this says it is still there — not deleted, not in the bin — and that
/// its checksum is the checksum of the local file, which is the file about to go.
pub fn confirm_audio_in_drive(db: &Database, event_id: i64) -> Result<()> {
    let backup = db
        .backup(event_id)?
        .filter(|backup| backup.backed_up_at.is_some())
        .ok_or_else(|| anyhow!("this recording has not been backed up"))?;
    let file_id = backup
        .audio_file_id
        .ok_or_else(|| anyhow!("this recording's audio was not part of its backup"))?;
    let event = db
        .event(event_id)?
        .ok_or_else(|| anyhow!("no recording with id {event_id}"))?;
    let path = event
        .audio_path
        .ok_or_else(|| anyhow!("this recording has no audio file"))?;
    let local = std::fs::read(&path).with_context(|| format!("could not read {path}"))?;

    let token = drive::access_token()?;
    let stored = drive::file(&token, &file_id)?
        .ok_or_else(|| anyhow!("the backup of the audio is no longer in Google Drive"))?;
    if stored.trashed {
        bail!("the backup of the audio is in the Google Drive bin");
    }
    check_stored(&stored, &sha256_hex(&local), local.len() as u64)
        .context("the audio in Google Drive is not the same as the file here")
}

/// Makes `Hearsay Backups` and every section folder in Drive, if they are not there.
///
/// Done once when backups start rather than as each folder is first needed, so the user
/// sees the whole structure at once — and can file their own copies into it. Under
/// `drive.file` Hearsay cannot see a folder the user made by hand, so a section folder the
/// user created would otherwise be shadowed by a second one of the same name.
pub fn prepare_folders(db: &Database) -> Result<()> {
    let token = drive::access_token()?;
    let root = folder_id(db, &token, ROOT, None)?;
    for name in classify::FOLDERS.iter().map(|(name, _)| *name).chain([UNSORTED]) {
        folder_id(db, &token, name, Some(&root))?;
    }
    Ok(())
}

/// Uploads whatever of the backup is still missing, saving progress after each file.
fn send(db: &Database, event: &Event, backup: &mut Backup, speaker: Option<&str>) -> Result<()> {
    let token = drive::access_token()?;
    let root = folder_id(db, &token, ROOT, None)?;
    let folder = folder_id(db, &token, &backup.folder, Some(&root))?;

    if backup.transcript_file_id.is_none() {
        let markdown = transcript_markdown(db, event, &backup.name, speaker)?;
        let id = verified_upload(
            &token,
            &format!("{}.md", backup.name),
            "text/markdown",
            &folder,
            markdown.into_bytes(),
        )?;
        backup.transcript_file_id = Some(id);
        db.save_backup(backup)?;
    }

    if backup.audio_file_id.is_none() {
        if let Some(path) = event.audio_path.as_deref().map(Path::new) {
            if !path.is_file() {
                bail!("the audio file is missing from {}", path.display());
            }
            let (extension, mime) = if crate::compress::is_compressed(path) {
                ("m4a", "audio/mp4")
            } else {
                ("wav", "audio/wav")
            };
            let bytes = std::fs::read(path)
                .with_context(|| format!("could not read {}", path.display()))?;
            let id = verified_upload(
                &token,
                &format!("{}.{extension}", backup.name),
                mime,
                &folder,
                bytes,
            )?;
            backup.audio_file_id = Some(id);
            db.save_backup(backup)?;
        }
    }
    Ok(())
}

/// Uploads `bytes` and checks Drive kept exactly them, returning the new file's id.
fn verified_upload(token: &str, name: &str, mime: &str, folder: &str, bytes: Vec<u8>) -> Result<String> {
    let expected_hash = sha256_hex(&bytes);
    let expected_len = bytes.len() as u64;
    let stored = drive::upload(token, name, mime, folder, bytes)?;
    check_stored(&stored, &expected_hash, expected_len)?;
    Ok(stored.id)
}

/// Refuses a file Drive stored differently from what was sent.
///
/// The checksum when Drive gives one; the length when it does not, which it may for a
/// file it is still processing. A file with neither is not taken on trust.
fn check_stored(stored: &drive::DriveFile, expected_hash: &str, expected_len: u64) -> Result<()> {
    if let Some(hash) = &stored.sha256 {
        if !hash.eq_ignore_ascii_case(expected_hash) {
            bail!("Google Drive stored {} with a different checksum than was sent", stored.name);
        }
        return Ok(());
    }
    match stored.size.as_deref().and_then(|size| size.parse::<u64>().ok()) {
        Some(size) if size == expected_len => Ok(()),
        Some(size) => bail!(
            "Google Drive stored {size} bytes of {} and {expected_len} were sent",
            stored.name
        ),
        None => bail!("Google Drive did not say what it stored for {}", stored.name),
    }
}

/// Whether an error came from not reaching Google at all, rather than from Google
/// refusing something. The worker stops a pass on these: every later upload would fail the
/// same way.
pub fn is_offline(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The id of one of Hearsay's folders, from the cache when the cached one is still
/// there, otherwise found or made afresh.
fn folder_id(db: &Database, token: &str, name: &str, parent: Option<&str>) -> Result<String> {
    let mut cache: HashMap<String, String> = db
        .preference(FOLDER_IDS_KEY)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    if let Some(id) = cache.get(name) {
        // Checked, because the user can delete or move a folder in Drive at any time,
        // and uploading into a trashed folder would hide the backup in the bin.
        let alive = drive::file(token, id)?.is_some_and(|folder| {
            !folder.trashed && parent.is_none_or(|parent| folder.parents.iter().any(|p| p == parent))
        });
        if alive {
            return Ok(id.clone());
        }
    }

    let id = drive::folder(token, name, parent)?;
    cache.insert(name.to_string(), id.clone());
    db.set_preference(FOLDER_IDS_KEY, &serde_json::to_string(&cache)?)?;
    Ok(id)
}

/// A link to one of Hearsay's Drive folders, from the cache alone. `None` before the
/// folder has been made.
pub fn folder_link(db: &Database, name: &str) -> Option<String> {
    let cache: HashMap<String, String> = serde_json::from_str(&db.preference(FOLDER_IDS_KEY).ok()??).ok()?;
    cache.get(name).map(|id| format!("https://drive.google.com/drive/folders/{id}"))
}

/// The transcript file: title, date, summary if there is one, then every line.
fn transcript_markdown(db: &Database, event: &Event, name: &str, speaker: Option<&str>) -> Result<String> {
    let segments = db.segments(event.id)?;
    let markers = summary::markers(&db.mute_spans(event.id)?, &db.capture_spans(event.id)?);
    Ok(render_markdown(event, name, speaker, &summary::render_transcript(&segments, &markers, speaker)))
}

fn render_markdown(event: &Event, name: &str, speaker: Option<&str>, transcript: &str) -> String {
    let started = event.started_at.with_timezone(&Local);
    let mut out = format!("# {}\n\n", event.display_title());
    out.push_str(&format!("- Date: {}\n", started.format("%A, %B %-d, %Y, %-I:%M %p")));
    if let Some(minutes) = event.duration_ms().map(|ms| ms / 60_000) {
        out.push_str(&format!("- Length: {minutes} min\n"));
    }
    if event.audio_path.is_some() {
        out.push_str(&format!("- Recording: {name}.m4a\n"));
    }
    out.push_str(&format!("- Hearsay recording #{}\n\n", event.id));

    if let Some(summary_md) = event.summary_md.as_deref().filter(|text| !text.trim().is_empty()) {
        out.push_str("## Summary\n\n");
        // One level down, so the summary's own headings sit under this one.
        for line in summary_md.trim().lines() {
            if line.starts_with('#') {
                out.push('#');
            }
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }

    let label = summary::speaker_or_default(speaker);
    out.push_str(&format!("## Transcript\n\n`{label}` is you; `Them` is everyone else.\n\n"));
    if transcript.trim().is_empty() {
        out.push_str("_No transcript._\n");
    }
    for line in transcript.lines() {
        out.push_str(line);
        out.push_str("  \n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: i64, started: DateTime<Utc>) -> Event {
        Event {
            id,
            title: "Google Interview 1".into(),
            ai_title: None,
            calendar_event_id: None,
            started_at: started,
            ended_at: Some(started + chrono::Duration::minutes(46)),
            mode: "conversation".into(),
            audio_path: Some("/r/20261016-170000-98.m4a".into()),
            summary_md: Some("## The role\n\n* Twelve weeks".into()),
            model_used: None,
            created_at: started,
            transcribed_at: Some(started),
            audio_deleted_at: None,
        }
    }

    #[test]
    fn a_name_carries_the_date_the_title_and_the_id() {
        let at = DateTime::parse_from_rfc3339("2026-10-16T17:00:00Z").expect("date").with_timezone(&Utc);
        let name = file_name(&event(98, at), "Google: Interview / 1");
        assert!(name.ends_with(" - Google Interview 1 (#98)"), "{name}");
        assert!(name.starts_with("2026-10-1"), "{name}");
        assert!(!name.contains(':') && !name.contains('/'));
    }

    #[test]
    fn only_finished_transcribed_compressed_recordings_after_backups_began_are_ready() {
        let since = Utc::now() - chrono::Duration::days(1);
        let fresh = event(1, Utc::now());
        assert!(ready(&fresh, since));

        assert!(!ready(&event(2, since - chrono::Duration::hours(1)), since), "from before backups began");

        let mut untranscribed = event(3, Utc::now());
        untranscribed.transcribed_at = None;
        assert!(!ready(&untranscribed, since));

        let mut still_wav = event(4, Utc::now());
        still_wav.audio_path = Some("/r/x.wav".into());
        assert!(!ready(&still_wav, since), "waits for compression");

        let mut no_audio = event(5, Utc::now());
        no_audio.audio_path = None;
        assert!(ready(&no_audio, since), "a transcript alone is still worth backing up");
    }

    #[test]
    fn a_stored_file_must_match_what_was_sent() {
        let sent = b"hello".to_vec();
        let hash = sha256_hex(&sent);
        let stored = |sha: Option<&str>, size: Option<&str>| drive::DriveFile {
            id: "x".into(),
            name: "a.md".into(),
            size: size.map(str::to_string),
            sha256: sha.map(str::to_string),
            trashed: false,
            parents: vec![],
        };
        assert!(check_stored(&stored(Some(&hash.to_uppercase()), None), &hash, 5).is_ok());
        assert!(check_stored(&stored(Some("00"), Some("5")), &hash, 5).is_err(), "checksum wins");
        assert!(check_stored(&stored(None, Some("5")), &hash, 5).is_ok());
        assert!(check_stored(&stored(None, Some("4")), &hash, 5).is_err());
        assert!(check_stored(&stored(None, None), &hash, 5).is_err(), "nothing is taken on trust");
    }

    #[test]
    fn the_transcript_file_nests_the_summary_and_lists_every_line() {
        let at = Utc::now();
        let text = render_markdown(&event(98, at), "N", Some("Grace"), "[00:01] Grace: Hi\n[00:02] Them: Hello\n");
        assert!(text.starts_with("# Google Interview 1\n"));
        assert!(text.contains("## Summary\n\n### The role"), "{text}");
        assert!(text.contains("- Recording: N.m4a"));
        assert!(text.contains("`Grace` is you"));
        assert!(text.contains("[00:02] Them: Hello"));
    }

    /// Only audio that is both here and confirmed uploaded is ever offered for deletion.
    #[test]
    fn only_backed_up_audio_still_on_disk_is_offered_to_free() {
        let db = Database::open_in_memory().expect("opens");
        let dir = std::env::temp_dir().join(format!("hearsay-freeable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, vec![0u8; 1000]).expect("writes");
            path.display().to_string()
        };
        let row = |event_id, audio: Option<&str>, done: bool| Backup {
            event_id,
            folder: "1 - Interviews".into(),
            name: "n".into(),
            transcript_file_id: Some("t".into()),
            audio_file_id: audio.map(str::to_string),
            backed_up_at: done.then(Utc::now),
            sorted_at: None,
            last_error: None,
            last_attempt_at: None,
        };
        let new = |title, path: Option<&str>| {
            db.create_event(title, "conversation", Utc::now(), path, None).expect("event")
        };

        let offered = new("Backed up", Some(&file("a.m4a")));
        db.save_backup(&row(offered, Some("a"), true)).expect("saves");
        let unfinished = new("Half done", Some(&file("b.m4a")));
        db.save_backup(&row(unfinished, None, false)).expect("saves");
        let transcript_only = new("No audio uploaded", Some(&file("c.m4a")));
        db.save_backup(&row(transcript_only, None, true)).expect("saves");
        let gone = new("File gone", Some(&dir.join("missing.m4a").display().to_string()));
        db.save_backup(&row(gone, Some("d"), true)).expect("saves");
        new("Never backed up", Some(&file("e.m4a")));

        let listed: Vec<i64> = freeable(&db).expect("lists").iter().map(|f| f.event.id).collect();
        assert_eq!(listed, vec![offered]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sorting_is_on_unless_switched_off() {
        let db = Database::open_in_memory().expect("opens");
        assert!(auto_sort(&db));
        db.set_preference(AUTO_SORT_KEY, "off").expect("sets");
        assert!(!auto_sort(&db));
        db.set_preference(AUTO_SORT_KEY, "on").expect("sets");
        assert!(auto_sort(&db));
    }

    #[test]
    fn nothing_is_pending_until_drive_is_first_connected_and_that_moment_sticks() {
        let db = Database::open_in_memory().expect("opens");
        assert!(pending(&db).expect("reads").is_empty());
        start_from_now(&db).expect("starts");
        let first = db.preference(SINCE_KEY).expect("reads");
        start_from_now(&db).expect("again");
        assert_eq!(db.preference(SINCE_KEY).expect("reads"), first, "reconnecting does not move it");
    }
}
