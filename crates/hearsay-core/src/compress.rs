//! Shrinking a recording once it has been transcribed.
//!
//! A recording is captured as a 16-bit WAV, and it has to be: the header is rewritten as
//! the recording runs, so a file cut short by sleep, a crash or a dead battery is still
//! readable and `wav::repair` can adopt it on the next launch. An MP4 cut short is not —
//! its index is written last — so compressing *while* recording would trade a few hundred
//! megabytes for the whole meeting whenever the process dies. Nothing here changes that.
//!
//! Once the transcript is stored, though, the WAV has done its job. It is kept for
//! playback, seeking, saving a copy and re-transcribing, and none of those need 16-bit
//! PCM at roughly 700 MB an hour. So the finished recording is converted to AAC — the same
//! `afconvert` pass and bitrate as an `.m4a` export, around 43 MB an hour — and the WAV is
//! removed only after the copy has been checked against it.
//!
//! The two places that still need PCM ask for it through [`readable_wav`]: the
//! transcription sidecar, whose `soundfile`/libsndfile cannot decode AAC, and a span
//! export, which cuts on WAV frame boundaries. Both get a scratch WAV decoded from the
//! `.m4a`, removed however the call ends.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// How far the compressed copy's length may drift from the original's.
///
/// AAC is coded in frames of 1024 samples and carries a priming delay, so the two
/// lengths are never identical to the sample. Half a second is far past that rounding and
/// far short of anything that would mean audio went missing.
const DURATION_TOLERANCE_SECONDS: f64 = 0.5;

/// Whether a recording's file has already been through [`compress_recording`].
pub fn is_compressed(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("m4a"))
}

/// What a compression pass produced.
#[derive(Debug, Clone)]
pub struct Compressed {
    /// The checked `.m4a`, beside the WAV it was made from.
    pub path: PathBuf,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Writes a checked AAC copy of `wav` beside it, as `<same name>.m4a`.
///
/// **Does not remove the WAV and does not touch the database.** The caller points the
/// recording at the new file first and removes the WAV second, so that a failure between
/// the two leaves a spare file rather than a recording pointing at nothing.
///
/// The copy is written under a working name and renamed only once its channel count and
/// length match the original, so a `.m4a` with the final name is always a complete one.
pub fn compress_recording(wav: &Path) -> Result<Compressed> {
    if !wav.is_file() {
        bail!("the audio file is missing from {}", wav.display());
    }
    if is_compressed(wav) {
        bail!("{} is already compressed", wav.display());
    }

    let destination = wav.with_extension("m4a");
    let partial = wav.with_extension("compressing.m4a");
    // Left behind by a pass that died partway. Never the real copy: that only ever exists
    // under the final name.
    let _ = std::fs::remove_file(&partial);

    crate::export::convert_to_m4a(wav, &partial)?;

    if let Err(error) = check_copy(wav, &partial) {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }

    std::fs::rename(&partial, &destination).with_context(|| {
        let _ = std::fs::remove_file(&partial);
        format!("could not move the compressed copy to {}", destination.display())
    })?;

    Ok(Compressed {
        bytes_before: file_len(wav)?,
        bytes_after: file_len(&destination)?,
        path: destination,
    })
}

/// Refuses a copy that is not the same recording as the original.
///
/// A converter that exits cleanly having written a truncated or mono file is exactly the
/// silent failure this project treats as a bug, and here it would cost the audio for good:
/// the WAV is deleted on the strength of this check.
fn check_copy(original: &Path, copy: &Path) -> Result<()> {
    let before = describe(original)?;
    let after = describe(copy)?;

    if before.channels != after.channels {
        bail!(
            "the compressed copy has {} channel(s) and the recording has {}",
            after.channels,
            before.channels
        );
    }
    if (before.seconds - after.seconds).abs() > DURATION_TOLERANCE_SECONDS {
        bail!(
            "the compressed copy is {:.1}s long and the recording is {:.1}s",
            after.seconds,
            before.seconds
        );
    }
    Ok(())
}

/// What `afinfo` reports about an audio file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioInfo {
    pub channels: u32,
    pub seconds: f64,
}

/// Reads an audio file's channel count and length with `/usr/bin/afinfo`.
///
/// `afinfo` ships with macOS beside `afconvert`, and reads WAV and MP4 alike, so both
/// sides of a comparison are measured by the same tool.
pub fn describe(path: &Path) -> Result<AudioInfo> {
    let output = Command::new("/usr/bin/afinfo")
        .arg(path)
        .output()
        .context("could not run /usr/bin/afinfo, the macOS audio inspector")?;
    if !output.status.success() {
        bail!("could not read {}", path.display());
    }
    parse_afinfo(&String::from_utf8_lossy(&output.stdout))
        .with_context(|| format!("could not make sense of afinfo's report on {}", path.display()))
}

/// Picks the channel count and duration out of `afinfo`'s report.
fn parse_afinfo(report: &str) -> Option<AudioInfo> {
    let mut channels = None;
    let mut seconds = None;
    for line in report.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Data format:") {
            channels = rest.split_whitespace().next().and_then(|n| n.parse().ok());
        } else if let Some(rest) = line.strip_prefix("estimated duration:") {
            seconds = rest.split_whitespace().next().and_then(|n| n.parse().ok());
        }
    }
    Some(AudioInfo {
        channels: channels?,
        seconds: seconds?,
    })
}

/// A WAV that can be read in place of a recording's file.
///
/// Either the recording itself, when it is still a WAV, or a scratch WAV decoded from its
/// `.m4a` and removed when this goes out of scope.
pub enum Readable {
    Original(PathBuf),
    Decoded(Scratch),
}

impl Readable {
    pub fn path(&self) -> &Path {
        match self {
            Self::Original(path) => path,
            Self::Decoded(scratch) => &scratch.path,
        }
    }
}

/// Returns a WAV with the same audio as `path`, decoding it if it has been compressed.
///
/// The decode keeps the channel count, so a `conversation` recording comes back stereo
/// with the microphone still on the left — transcription reads the channels separately.
/// Blocks for as long as the decode takes, a few seconds for a long meeting.
pub fn readable_wav(path: &Path) -> Result<Readable> {
    if !is_compressed(path) {
        return Ok(Readable::Original(path.to_path_buf()));
    }
    if !path.is_file() {
        bail!("the audio file is missing from {}", path.display());
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let scratch = Scratch {
        path: crate::paths::data_dir()?.join(format!(
            "decoding-{}-{}.wav",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )),
    };

    let output = Command::new("/usr/bin/afconvert")
        .arg("-f")
        .arg("WAVE")
        .arg("-d")
        .arg("LEI16")
        .arg(path)
        .arg(&scratch.path)
        .output()
        .context("could not run /usr/bin/afconvert, the macOS audio converter")?;
    if !output.status.success() || file_len(&scratch.path).unwrap_or(0) == 0 {
        bail!(
            "could not decode {}: {}",
            path.display(),
            crate::export::diagnosis(&output)
        );
    }

    Ok(Readable::Decoded(scratch))
}

/// A decoded WAV in Hearsay's own directory, removed when it goes out of scope.
///
/// In `Drop` so the error paths clean up too: a failed transcription that left a few
/// hundred megabytes behind would undo the reason the recording was compressed.
pub struct Scratch {
    path: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.path.exists() {
            if let Err(error) = std::fs::remove_file(&self.path) {
                tracing::warn!(
                    "could not remove the decoded scratch file {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}

fn file_len(path: &Path) -> Result<u64> {
    Ok(std::fs::metadata(path)
        .with_context(|| format!("could not read {}", path.display()))?
        .len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hearsay-compress-{}-{name}", std::process::id()))
    }

    #[test]
    fn knows_a_compressed_recording_by_its_extension() {
        assert!(is_compressed(Path::new("/x/20261204-170618-152.m4a")));
        assert!(is_compressed(Path::new("/x/a.M4A")));
        assert!(!is_compressed(Path::new("/x/20261204-170618-152.wav")));
        assert!(!is_compressed(Path::new("/x/no-extension")));
    }

    #[test]
    fn reads_channels_and_length_from_afinfo() {
        let report = "File:           a.m4a\nFile type ID:   m4af\nNum Tracks:     1\n\
                      ----\nData format:     2 ch,  48000 Hz, aac (0x00000000)\n\
                      estimated duration: 1545.290000 sec\naudio bytes: 1\n";
        assert_eq!(
            parse_afinfo(report),
            Some(AudioInfo { channels: 2, seconds: 1545.29 })
        );
        assert_eq!(parse_afinfo("nothing useful"), None);
    }

    /// The whole pass against a real WAV: smaller, same shape, checked, and the WAV left
    /// for the caller to remove.
    #[test]
    fn compresses_a_recording_and_leaves_the_original_for_the_caller() {
        let wav = temp("whole.wav");
        write_wav(&wav, 2, 3_000);

        let done = compress_recording(&wav).expect("the compression should succeed");

        assert_eq!(done.path, wav.with_extension("m4a"));
        assert!(done.bytes_after * 4 < done.bytes_before, "{done:?}");
        assert!(wav.exists(), "removing the WAV is the caller's decision");
        assert!(!wav.with_extension("compressing.m4a").exists(), "no working file left");
        let info = describe(&done.path).expect("the copy is readable");
        assert_eq!(info.channels, 2);
        assert!((info.seconds - 3.0).abs() < DURATION_TOLERANCE_SECONDS, "{info:?}");

        std::fs::remove_file(&wav).ok();
        std::fs::remove_file(&done.path).ok();
    }

    /// A listen-only recording is mono and must stay mono: transcription reads its
    /// channel count to know what it is holding.
    #[test]
    fn keeps_a_mono_recording_mono() {
        let wav = temp("mono.wav");
        write_wav(&wav, 1, 1_000);
        let done = compress_recording(&wav).expect("the compression should succeed");
        assert_eq!(describe(&done.path).expect("readable").channels, 1);
        std::fs::remove_file(&wav).ok();
        std::fs::remove_file(&done.path).ok();
    }

    #[test]
    fn refuses_a_missing_or_already_compressed_file() {
        assert!(compress_recording(Path::new("/nonexistent/hearsay/never.wav")).is_err());
        let m4a = temp("already.m4a");
        std::fs::write(&m4a, b"x").expect("fixture");
        assert!(compress_recording(&m4a).is_err());
        std::fs::remove_file(&m4a).ok();
    }

    /// A file the converter cannot read leaves nothing behind, under either name.
    #[test]
    fn a_failed_conversion_leaves_no_copy() {
        let wav = temp("garbage.wav");
        std::fs::write(&wav, b"this is not audio").expect("fixture");
        assert!(compress_recording(&wav).is_err());
        assert!(!wav.with_extension("m4a").exists());
        assert!(!wav.with_extension("compressing.m4a").exists());
        assert!(wav.exists(), "the original is never touched");
        std::fs::remove_file(&wav).ok();
    }

    #[test]
    fn a_copy_of_a_different_length_is_refused() {
        let long = temp("long.wav");
        let short = temp("short.wav");
        write_wav(&long, 2, 3_000);
        write_wav(&short, 2, 1_000);
        let error = check_copy(&long, &short).expect_err("lengths differ").to_string();
        assert!(error.contains("long"), "{error}");
        std::fs::remove_file(&long).ok();
        std::fs::remove_file(&short).ok();
    }

    #[test]
    fn a_copy_with_fewer_channels_is_refused() {
        let stereo = temp("stereo.wav");
        let mono = temp("mono-copy.wav");
        write_wav(&stereo, 2, 1_000);
        write_wav(&mono, 1, 1_000);
        let error = check_copy(&stereo, &mono).expect_err("channels differ").to_string();
        assert!(error.contains("channel"), "{error}");
        std::fs::remove_file(&stereo).ok();
        std::fs::remove_file(&mono).ok();
    }

    /// What transcription and span export rely on: a compressed recording decodes back
    /// to a stereo WAV of the same length, and the scratch file is gone afterwards.
    #[test]
    fn decodes_a_compressed_recording_for_readers_that_need_pcm() {
        let wav = temp("decode.wav");
        write_wav(&wav, 2, 2_000);
        let done = compress_recording(&wav).expect("compressed");

        let readable = readable_wav(&done.path).expect("decoded");
        let scratch = readable.path().to_path_buf();
        assert_ne!(scratch, done.path);
        let info = describe(&scratch).expect("the decode is readable");
        assert_eq!(info.channels, 2);
        assert!((info.seconds - 2.0).abs() < DURATION_TOLERANCE_SECONDS, "{info:?}");
        drop(readable);
        assert!(!scratch.exists(), "the scratch WAV is removed");

        std::fs::remove_file(&wav).ok();
        std::fs::remove_file(&done.path).ok();
    }

    #[test]
    fn an_uncompressed_recording_is_read_in_place() {
        let path = Path::new("/x/recording.wav");
        assert_eq!(readable_wav(path).expect("no decode needed").path(), path);
    }

    /// A tone, written by hand so the tests need no fixture files.
    fn write_wav(path: &Path, channels: u16, ms: u32) {
        let rate = 48_000u32;
        let frames = rate / 1000 * ms;
        let data_len = frames * channels as u32 * 2;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let value = ((frame as f32 * 0.05).sin() * 8_000.0) as i16;
            for _ in 0..channels {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        std::fs::write(path, bytes).expect("the fixture wav should be written");
    }
}
