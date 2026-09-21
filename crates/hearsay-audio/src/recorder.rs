//! Running a recording session.
//!
//! One reader thread per source feeds a shared [`Mixer`]; a writer thread drains it on a
//! wall clock and appends to the WAV. The session outlives any single command, so
//! everything the UI needs to display lives behind a mutex it can read at any time.
//!
//! The microphone guarantee is structural, not a runtime check: while a session is in
//! [`Mode::ListenOnly`] there is no branch in this file that holds a microphone. There is
//! nothing to disable and nothing to get wrong. A session can be *moved* to
//! [`Mode::Conversation`] mid-recording — see [`Recording::set_mode`] — and that is the
//! one and only place a microphone comes into existence, on a deliberate press.

use crate::echo::{detect_bleed, split_stereo, EchoDetection};
use crate::mic::MicSource;
use crate::mix::downmix_to_mono;
use crate::mixer::{resample_mono, Channel, Mixer, SCRUB_WINDOW_SECONDS};
use crate::source::{AudioFormat, AudioSource, Chunk};
use crate::wav::{promote_to_stereo, WavWriter};
use crate::{AudioError, HelperSource, Mode, Result, TapTarget};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a reader waits for audio before looping to check whether it should stop.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How often the writer commits elapsed frames to disk.
const WRITE_INTERVAL: Duration = Duration::from_millis(100);

/// Audio kept for echo analysis. Two seconds is plenty to correlate and small enough to
/// hold without thinking about it.
const ANALYSIS_SECONDS: usize = 2;

/// How soon after starting to check for echo, and how often after that.
///
/// Once early, so the user can put headphones on before the meeting gets going, then
/// once a minute — an echo can appear mid-call when someone unplugs their headphones.
const FIRST_ECHO_CHECK: Duration = Duration::from_secs(12);
const ECHO_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How much of the meter's level survives a tick with nothing new arriving.
///
/// Readers hand over audio every POLL_INTERVAL and the writer reads the level every
/// WRITE_INTERVAL; the two are the same length and are not synchronised, so some ticks
/// see two chunks and some see none. Reported raw, the meter would stutter to zero
/// between chunks — and the UI, which samples it five times slower again, would catch
/// those gaps at random and look like it was losing audio.
///
/// Rises are instant and only the fall is smoothed, which is ordinary peak-meter
/// ballistics. At this rate a tap that dies goes dark in about a second: far too quick
/// to hide a real failure, far too slow to flicker.
const METER_FALL_PER_TICK: f32 = 0.55;

/// Below this the meter is dark, rather than trailing a decay nobody can see forever.
const METER_FLOOR: f32 = 1e-4;

/// How much dropped audio counts as losing audio rather than trimming clock drift.
///
/// The mixer trims a channel that runs ahead of the clock, and two devices at a nominal
/// 48 kHz drift by a few samples a minute, so a long meeting drops a little in normal
/// operation. A whole second is far beyond drift and means the writer is being starved —
/// usually by something else on the machine eating the CPU.
const DROPPED_AUDIO_ALARM_MS: u64 = 1_000;

/// How long a microphone may go without delivering a buffer before the mixer stops
/// waiting on it.
///
/// Short on purpose, and for two independent reasons. An open input device delivers
/// buffers at a fixed rate whatever the room is doing — the largest buffer any CoreAudio
/// input negotiates is a few tens of milliseconds — so half a second with none at all is
/// already conclusive rather than a guess. And the system queue has only
/// `BACKLOG_SLACK_SECONDS` of room above the commit delay before it starts evicting
/// audio, so a longer grace would be paid for in exactly the dropped system audio this
/// exists to prevent.
///
/// This is only the point at which the *file* stops waiting, which is harmless and
/// reversible. Deciding the microphone is gone, and saying so, is a stronger claim and
/// waits longer — see [`MIC_LOST_AFTER`].
const MIC_STALL_GRACE: f64 = 0.6;

/// How long a microphone must deliver nothing before the recording says it is gone.
///
/// Longer than [`MIC_STALL_GRACE`] because it answers a different question. Releasing the
/// file is cheap, reversible and needs only a suspicion; telling the user their microphone
/// has failed, and writing a `no_microphone` span into the transcript, is an assertion
/// about what the recording could hear and it should not be made about a hiccup. Three
/// seconds is a device that is not coming back on its own.
const MIC_LOST_AFTER: f64 = 3.0;

/// How long the system tap may deliver nothing before the file stops waiting on it.
///
/// Unlike a microphone, a tap delivering nothing is **not evidence of a fault**: a
/// process tap is silent — no buffers at all, not buffers of zeros — whenever the app it
/// follows is quiet. That is every pause in the conversation. So this is not a fault
/// threshold and nothing is reported when it trips; it only releases the microphone
/// channel, which `Mixer::committable_frames` would otherwise hold back for as long as
/// the other side stayed quiet.
///
/// Matched to [`MIC_STALL_GRACE`] for the same two reasons: comfortably longer than any
/// buffer a CoreAudio device negotiates, so ordinary jitter never pads ahead of audio
/// that was about to arrive and pushes it late; and comfortably inside
/// `BACKLOG_SLACK_SECONDS`, so the wait is never paid for in evicted microphone audio.
const SYSTEM_STALL_GRACE: f64 = 0.6;

/// What the UI reads while a recording is running.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RecordingStatus {
    pub elapsed_ms: u64,
    pub frames_written: u64,
    /// Loudest audio to have arrived recently on either channel, for a meter.
    ///
    /// Read from what the mixer is being fed, not from what the writer has committed.
    /// Conversation mode holds its first minute back for the scrub, so a meter fed from
    /// committed frames sits at zero through all of it — and a recording that is
    /// capturing normally then looks identical to one whose tap is dead. Distinguishing
    /// those two is the entire job of the meter.
    pub peak: f32,
    /// The same reading for the microphone alone. Zero whenever no microphone is open,
    /// and zero while muted, because that is what is reaching the file.
    pub mic_peak: f32,
    /// The same reading for the system tap alone.
    ///
    /// Split out because the combined figure cannot answer the question a meter is
    /// really asked in conversation mode. One set of bars moving says *something* is
    /// being captured; it does not say whether the microphone is among it, and a mic
    /// that never came up looks the same as a quiet room.
    pub system_peak: f32,
    /// True once the system tap has produced a non-zero sample. If this stays false
    /// while a recording runs, the recording is silent and the user needs to know now
    /// rather than at playback.
    pub has_audio: bool,
    /// True once the microphone has produced a non-zero sample. False for as long as a
    /// session has never been in conversation mode, because until then there is no
    /// microphone.
    pub has_mic_audio: bool,
    /// Seconds since the system tap last delivered a non-zero sample, reset every time
    /// one arrives.
    ///
    /// [`Self::has_audio`] cannot answer the question the meter is actually asked. It
    /// says whether the tap *ever* worked, so one notification chime in the first
    /// seconds of a meeting leaves it true for the rest of the recording — and a tap
    /// that dies at minute three then reads exactly like one that is working. This is
    /// the reading that stays true to what is happening now.
    pub system_silent_seconds: f64,
    /// The same for the microphone, and zero whenever no microphone is open.
    ///
    /// Kept apart from the system figure because they fail for unrelated reasons and
    /// a combined one would hide whichever channel was still working.
    pub mic_silent_seconds: f64,
    /// Seconds the system tap has gone without handing over a buffer *at all*.
    ///
    /// **Not on its own evidence of a fault.** A process tap is driven by the tapped
    /// app's output: when that app plays nothing it delivers no buffers rather than
    /// buffers of zeros, so this climbs during any quiet stretch of a meeting. Only the
    /// helper can tell the two apart, because only it checks whether the target was
    /// provably playing — read `silent_while_audio_playing` for the corroborated claim
    /// and treat this as supporting detail.
    pub system_stalled_seconds: f64,
    /// Seconds the microphone has gone without handing over a buffer. Zero whenever no
    /// microphone is open.
    ///
    /// Unlike the tap, this *is* evidence on its own. An open input device delivers
    /// buffers at a fixed rate whatever the room is doing, so a count that stops moving
    /// means the device stopped — not that nobody is talking.
    pub mic_stalled_seconds: f64,
    /// The microphone stopped delivering audio while nobody asked it to.
    ///
    /// An input device that went away mid-recording: an interface unplugged, AirPods
    /// disconnected, a USB microphone knocked out of its port. The verdict, where
    /// [`Self::mic_stalled_seconds`] is the evidence — a stall of a few hundred
    /// milliseconds is a hiccup and is not worth a word to anybody, and only past
    /// [`MIC_LOST_AFTER`] is this set.
    ///
    /// **Clears if the device starts delivering again.** A warning that cannot go away is
    /// one people learn to ignore, and the stretch that was missed is written down as a
    /// `no_microphone` span either way, so nothing is lost by letting the live alarm
    /// clear.
    ///
    /// False whenever no microphone is open, including after a deliberate switch down:
    /// that is the user's own press, not a fault.
    pub microphone_lost: bool,
    /// The helper reported capturing zeros while audio was provably playing.
    pub silent_while_audio_playing: bool,
    /// Apps playing audio that the tap is not following.
    ///
    /// The one signal that can catch a tap pointed at the wrong app, which is otherwise
    /// invisible: every other check asks whether the *target* is playing, so a tap on
    /// the wrong source stays quiet precisely when it is most wrong.
    pub others_playing: Vec<String>,
    /// The system tap could not be restarted after a mode switch, so the recording is
    /// carrying on with the microphone alone.
    ///
    /// Switching to conversation mid-recording has to take the tap down to open the
    /// microphone promptly. Almost always it comes straight back; when it does not, the
    /// right channel is over for the rest of the session and saying nothing would leave
    /// the user recording a meeting they can no longer hear.
    pub system_audio_lost: bool,
    pub muted: bool,
    /// Set when the other party's voice is bleeding into the microphone. Advisory: it
    /// suggests headphones and changes nothing about the recording.
    pub echo: Option<EchoDetection>,
    /// Audio captured but discarded because a channel outran the clock. Small values are
    /// normal — the mixer trims drift — so read [`Self::losing_audio`] to decide whether
    /// it matters.
    pub dropped_ms: u64,
    /// True once enough audio has been dropped to be a real gap rather than drift.
    ///
    /// Dropped audio leaves no marker in the transcript, so unlike a muted span it cannot
    /// be explained after the fact. The user has to hear about it while the recording is
    /// still running and something can be done about it.
    pub losing_audio: bool,
}

/// A stretch of a recording, in milliseconds from its start.
pub type Span = (i64, i64);

/// A completed mute span, in milliseconds from the start of the recording.
pub type MuteSpan = Span;

/// The result of a finished session.
#[derive(Debug, Clone)]
pub struct RecordingOutcome {
    pub path: PathBuf,
    pub frames: u64,
    pub duration_ms: u64,
    pub format: AudioFormat,
    /// False means every sample written was zero.
    pub produced_audio: bool,
    /// Frames written in which every channel was zero.
    ///
    /// [`Self::produced_audio`] is a yes-or-no about the whole file, and a file can pass
    /// it on a single notification chime while holding no speech at all — which is
    /// exactly how a lost interview looked. This says *how much* of the recording is
    /// silence, which is the figure that separates a quiet meeting from a failed one.
    pub silent_frames: u64,
    /// Every stretch during which the microphone was writing zeros.
    pub mute_spans: Vec<MuteSpan>,
    /// Every stretch during which no microphone was open at all.
    ///
    /// Empty unless the session's mode changed: a recording that stayed in one mode says
    /// which one it was, and marking the whole of a listen-only transcript as having no
    /// microphone would be noise. Once the mode has moved, though, the transcript has
    /// stretches with a mic channel and stretches without, and the reader cannot tell
    /// which is which from the audio.
    pub no_microphone_spans: Vec<Span>,
    /// Every stretch during which the system tap was down while its aggregate device was
    /// destroyed so a microphone could be opened.
    ///
    /// Under a second in normal operation, and written into the file as true silence so
    /// the timeline still matches the clock. Recorded for the same reason a muted span
    /// is: it is missing speech, and the file cannot say on its own that it was ever
    /// captured.
    pub system_gaps: Vec<Span>,
    /// Frames captured but never written, because a channel outran the clock.
    pub dropped_frames: u64,
}

impl RecordingOutcome {
    /// Milliseconds of captured audio that never reached the file.
    pub fn dropped_ms(&self) -> u64 {
        self.format.duration_ms(self.dropped_frames)
    }

    /// The mode the *file* is in, which is what transcription needs to know.
    ///
    /// Not the mode the session ended in. A recording that gained a microphone and then
    /// closed it again ends in listen-only while its file is stereo for good, and
    /// transcribing that as one mono channel would read the left channel as the whole
    /// recording — silence where the meeting was.
    pub fn layout_mode(&self) -> Mode {
        if self.format.channels >= 2 {
            Mode::Conversation
        } else {
            Mode::ListenOnly
        }
    }
}

/// Shared control surface, readable and writable from any thread.
struct Shared {
    mixer: Mutex<Mixer>,
    /// The output file.
    ///
    /// Behind a mutex rather than owned by the writer thread because a mode switch has to
    /// close it, rewrite it, and reopen it at a new channel count. Taking this lock is
    /// what parks the writer for the duration: it blocks on the same lock and comes back
    /// to the file it is about to append to. `None` only between those two moments.
    ///
    /// Lock order is **this before the mixer**, everywhere, without exception.
    writer: Mutex<Option<WavWriter>>,
    status: Mutex<RecordingStatus>,
    mute_spans: Mutex<Vec<MuteSpan>>,
    /// Start of the mute span currently open, if any.
    mute_started_ms: Mutex<Option<i64>>,
    no_microphone_spans: Mutex<Vec<Span>>,
    /// When the current stretch without a microphone began, if there is one.
    mic_closed_since: Mutex<Option<i64>>,
    system_gaps: Mutex<Vec<Span>>,
    stop: AtomicBool,
    /// Set by a mode switch to bring the next echo check forward. A user who has just
    /// opened their microphone is exactly who the headphones banner is for.
    recheck_echo: AtomicBool,
    /// Samples the microphone erased before they reached disk.
    scrubbed_samples: AtomicU64,
    /// Buffers each reader has taken from its source, silent ones included.
    ///
    /// The writer compares these across ticks. A figure that stops moving means the
    /// device stopped delivering; one that climbs while the meter reads zero is a quiet
    /// room. Reporting the second as the first would tell somebody their microphone had
    /// failed every time they stopped talking.
    mic_buffers: AtomicU64,
    system_buffers: AtomicU64,
    /// Whether the microphone has ever stopped delivering mid-recording.
    ///
    /// Sticky, unlike [`RecordingStatus::microphone_lost`], which clears when the device
    /// comes back. It decides whether the stretches without a microphone are worth
    /// writing down at all, and a recording whose microphone died and recovered still has
    /// a stretch the reader cannot account for from the audio.
    microphone_ever_lost: AtomicBool,
    /// The most recently committed stereo audio, kept for echo analysis.
    analysis: Mutex<Vec<f32>>,
}

impl Shared {
    /// Opens a stretch without a microphone, if one is not already open.
    ///
    /// Idempotent on purpose. A microphone that dies and is then deliberately switched
    /// off would otherwise open the stretch twice, and the second would move its start
    /// forward to the press — leaving the seconds the device was already dead unmarked,
    /// which is precisely the reading `CLAUDE.md` §8 forbids: a gap with no cause looks
    /// like a choice.
    fn open_no_microphone_span(&self, at_ms: i64) -> Result<()> {
        let mut open = self.mic_closed_since.lock().map_err(|_| poisoned())?;
        if open.is_none() {
            *open = Some(at_ms);
        }
        Ok(())
    }

    /// Ends the open stretch without a microphone, now that there is one.
    fn close_no_microphone_span(&self, at_ms: i64) -> Result<()> {
        if let Some(start) = self.mic_closed_since.lock().map_err(|_| poisoned())?.take() {
            self.no_microphone_spans
                .lock()
                .map_err(|_| poisoned())?
                .push((start, at_ms));
        }
        Ok(())
    }
}

/// One reader thread and the flag that retires it.
///
/// Retiring one source without ending the recording is what a mode switch does, so a
/// reader needs a stop signal of its own rather than sharing the session's.
struct Reader {
    handle: JoinHandle<()>,
    retire: Arc<AtomicBool>,
}

impl Reader {
    /// Winds the thread down and waits for it.
    ///
    /// The thread stops its source on the way out, which for the tap means the helper
    /// destroys the tap and the aggregate device — and `HelperSource::stop` waits for the
    /// process to exit, so once this returns those are provably gone.
    fn retire(self) {
        self.retire.store(true, Ordering::Relaxed);
        let _ = self.handle.join();
    }
}

/// A running session. Dropping it stops the recording.
pub struct Recording {
    shared: Arc<Shared>,
    system: Option<Reader>,
    mic: Option<Reader>,
    writer: Option<JoinHandle<Result<RecordingOutcome>>>,
    path: PathBuf,
    /// What to tap, kept so the tap can be started again after a mode switch has had to
    /// take it down.
    target: TapTarget,
    /// The rate of the output file. Every source is resampled to it, including a tap that
    /// comes back from a restart having negotiated something different.
    sample_rate: u32,
    mode: Mutex<Mode>,
    /// Whether the mode has ever changed. Decides whether the stretches with and without
    /// a microphone are worth writing down at all.
    switched: AtomicBool,
    started: Instant,
}

impl Recording {
    /// Starts recording to `path`.
    ///
    /// Returns an error rather than a running-but-useless session if a device cannot be
    /// obtained: no permission, no such process, no helper, no microphone.
    pub fn start(mode: Mode, target: TapTarget, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();

        // The only place a microphone is constructed at start. `Mode::ListenOnly` has no
        // path here — the match has no arm that opens an input device.
        //
        // Order matters, and not for a subtle reason: opening an input device *after*
        // the tap's aggregate device exists takes over four minutes on macOS, against
        // under 200 ms before it. Creating the aggregate device evidently leaves the
        // HAL in a state where opening a new input stream crawls. Microphone first, tap
        // second, and both open promptly.
        //
        // It is also the reason switching mode mid-recording costs a gap in the system
        // channel: there is no way to open a microphone later without taking the
        // aggregate device down first. See [`Recording::upgrade_to_conversation`].
        //
        // If the tap then fails, `mic` is dropped on the way out and `MicSource::drop`
        // closes the device — a failed start never leaves the microphone open.
        let mic = match mode {
            Mode::ListenOnly => None,
            Mode::Conversation => Some(MicSource::start()?),
        };

        let system = HelperSource::start(target.clone())?;
        let sample_rate = system.format().sample_rate;

        let output_format = AudioFormat::new(sample_rate, mode.channel_count());
        let writer = WavWriter::create(&path, output_format)?;

        // Conversation mode holds a minute of both channels back so the retroactive
        // scrub has something to erase. Listen-only has no microphone and therefore
        // nothing to scrub, so it commits immediately and keeps the on-disk file current.
        let delay_frames = match mode {
            Mode::ListenOnly => 0,
            Mode::Conversation => (sample_rate as usize) * SCRUB_WINDOW_SECONDS as usize,
        };

        let shared = Arc::new(Shared {
            mixer: Mutex::new(Mixer::with_delay(
                sample_rate,
                mode.channel_count(),
                delay_frames,
            )),
            writer: Mutex::new(Some(writer)),
            status: Mutex::new(RecordingStatus::default()),
            mute_spans: Mutex::new(Vec::new()),
            mute_started_ms: Mutex::new(None),
            no_microphone_spans: Mutex::new(Vec::new()),
            // Listen-only starts a stretch with no microphone at the very first sample.
            // It is only ever written down if the mode later changes.
            mic_closed_since: Mutex::new(match mode {
                Mode::ListenOnly => Some(0),
                Mode::Conversation => None,
            }),
            system_gaps: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            recheck_echo: AtomicBool::new(false),
            scrubbed_samples: AtomicU64::new(0),
            mic_buffers: AtomicU64::new(0),
            system_buffers: AtomicU64::new(0),
            microphone_ever_lost: AtomicBool::new(false),
            analysis: Mutex::new(Vec::new()),
        });

        let system_reader = spawn_system_reader(system, sample_rate, Arc::clone(&shared))?;
        let mic_reader = match mic {
            Some(mic) => Some(spawn_mic_reader(mic, sample_rate, Arc::clone(&shared))?),
            None => None,
        };

        let started = Instant::now();
        let writer_thread = spawn_writer(Arc::clone(&shared), started, sample_rate)?;

        Ok(Self {
            shared,
            system: Some(system_reader),
            mic: mic_reader,
            writer: Some(writer_thread),
            path,
            target,
            sample_rate,
            mode: Mutex::new(mode),
            switched: AtomicBool::new(false),
            started,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The mode the session is in *now*, which a switch can have changed.
    pub fn mode(&self) -> Mode {
        self.mode.lock().map(|mode| *mode).unwrap_or(Mode::ListenOnly)
    }

    /// Whether the file has a microphone channel, whatever mode the session is in now.
    /// Once true, always true: frames already written cannot be narrowed.
    pub fn has_mic_channel(&self) -> bool {
        self.shared
            .mixer
            .lock()
            .map(|mixer| mixer.channels() > 1)
            .unwrap_or(false)
    }

    pub fn status(&self) -> RecordingStatus {
        self.shared
            .status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default()
    }

    fn elapsed_ms(&self) -> i64 {
        self.started.elapsed().as_millis() as i64
    }

    // ---- switching mode mid-recording -------------------------------------------

    /// Moves a running recording to `mode`.
    ///
    /// Both directions are a deliberate press and neither is silent about what it costs.
    /// Going up opens a microphone that was never open, which is a change to what the
    /// recording can hear and is written into the transcript as one; going down closes it
    /// outright rather than muting it, so §4's guarantee applies for the rest of the
    /// session.
    pub fn set_mode(&mut self, mode: Mode) -> Result<Mode> {
        match mode {
            Mode::Conversation => self.upgrade_to_conversation(),
            Mode::ListenOnly => self.downgrade_to_listen_only(),
        }
    }

    /// Opens the microphone on a recording that has been listening only.
    ///
    /// This costs a sub-second gap in the system channel and cannot avoid it. The tap's
    /// aggregate device has to be destroyed before an input device will open in
    /// milliseconds rather than minutes, so for as long as that takes there is no tap.
    /// The gap is padded into the file as true silence and recorded as a span, because a
    /// stretch of missing speech that the file cannot account for is the one loss with
    /// nothing to show for it.
    ///
    /// The recording survives either device failing. If the microphone will not open, the
    /// tap goes back and the session stays in listen-only — which is what the user still
    /// believes it is. If the tap will not come back, the session carries on with the
    /// microphone alone and says so through [`RecordingStatus::system_audio_lost`].
    fn upgrade_to_conversation(&mut self) -> Result<Mode> {
        if self.mode() == Mode::Conversation {
            return Ok(Mode::Conversation);
        }
        let at_ms = self.elapsed_ms();

        // Held for the whole switch. The writer thread blocks on it and resumes against
        // the file this leaves behind. Taken through a handle of its own so the guard
        // does not borrow `self` for as long as it lives — the switch has readers to
        // swap out, and those need `&mut self`.
        let shared = Arc::clone(&self.shared);
        let mut slot = shared.writer.lock().map_err(|_| poisoned())?;

        // Everything captured so far belongs in the file as it stands, and nothing may
        // be left buffered across the boundary: a backlog on either side at the moment
        // the output widens would offset the two channels for the rest of the recording.
        let tail = self.shared.mixer.lock().map_err(|_| poisoned())?.drain();
        {
            let writer = slot.as_mut().ok_or_else(poisoned)?;
            writer.write_samples(&tail)?;
            // A valid, complete mono wav on disk before anything touches it, so an
            // interruption during the switch costs nothing already captured.
            writer.finalize()?;
        }
        // Close the descriptor: the rewrite renames a new file over this path.
        drop(slot.take());

        // The tap goes down first. This is the whole cost of the feature — see the note
        // in `Recording::start` about what happens to an input device opened while an
        // aggregate device exists.
        if let Some(system) = self.system.take() {
            system.retire();
        }

        // `MicSource::start` waits for the device to deliver a buffer before it returns.
        // A working microphone answers in about 200 ms, so §4's sub-second gap stands.
        // A broken one costs the length of that wait before the tap goes back, which is
        // the one case where the gap is longer than promised — and the right trade: the
        // gap is padded as true silence and written down as a span, where the failure it
        // catches used to cost the whole meeting's microphone channel with no marker at
        // all.
        let mic = match MicSource::start() {
            Ok(mic) => mic,
            Err(error) => {
                // Nothing has changed except that the tap is down. Put it back and leave
                // the recording where the user thinks it is.
                self.restore_tap(&mut slot, false, at_ms)?;
                return Err(error);
            }
        };

        let tap = HelperSource::start(self.target.clone());

        // The file becomes stereo whether or not the tap came back: the microphone is
        // open, so from here there are two channels to keep apart.
        self.resume_file(&mut slot, true)?;

        {
            let mut mixer = self.shared.mixer.lock().map_err(|_| poisoned())?;
            // Both queues were drained above, so the first stereo frame pairs microphone
            // and system audio captured at the same instant.
            mixer.set_channels(2);
            mixer.set_mic_present(true);
            // There is something to scrub from now on, so start holding audio back for
            // it. §6 is not optional in conversation mode.
            mixer.set_delay_frames(self.sample_rate as usize * SCRUB_WINDOW_SECONDS as usize);
        }

        // The window held mono frames. Correlating those against a stereo split would
        // compare the recording with itself.
        if let Ok(mut analysis) = self.shared.analysis.lock() {
            analysis.clear();
        }
        self.shared.recheck_echo.store(true, Ordering::Relaxed);

        self.mic = Some(spawn_mic_reader(
            mic,
            self.sample_rate,
            Arc::clone(&self.shared),
        )?);

        let lost_system_audio = match tap {
            Ok(tap) => {
                self.system = Some(spawn_system_reader(
                    tap,
                    self.sample_rate,
                    Arc::clone(&self.shared),
                )?);
                false
            }
            Err(error) => {
                // Not fatal, and not quiet either. The meeting is still being recorded
                // from the microphone; the other party is not.
                tracing::error!(
                    "the system audio tap did not come back after switching to \
                     conversation mode: {error}. The microphone is recording; system \
                     audio is not."
                );
                true
            }
        };

        self.close_no_microphone_span(at_ms)?;
        self.record_gap(at_ms)?;
        *self.mode.lock().map_err(|_| poisoned())? = Mode::Conversation;
        self.switched.store(true, Ordering::Relaxed);

        if let Ok(mut status) = self.shared.status.lock() {
            status.system_audio_lost = lost_system_audio;
            // `MicSource::start` does not return until the device has handed over a
            // buffer, so a microphone is provably delivering here.
            status.microphone_lost = false;
        }

        tracing::info!(
            "switched to conversation mode {} ms in; the microphone is open and the file \
             is stereo from here",
            at_ms
        );
        Ok(Mode::Conversation)
    }

    /// Closes the microphone on a running conversation recording.
    ///
    /// Not the same as muting. Mute leaves the input device open and writes zeros; this
    /// releases the device, so for the rest of the session §4's guarantee holds and it is
    /// physically impossible for room audio to reach disk.
    ///
    /// Costs nothing: the tap is untouched, and the file stays stereo because the frames
    /// already written have two channels and cannot be narrowed. The left channel goes to
    /// true zeros once the microphone's buffered audio runs out.
    fn downgrade_to_listen_only(&mut self) -> Result<Mode> {
        if self.mode() == Mode::ListenOnly {
            return Ok(Mode::ListenOnly);
        }
        let at_ms = self.elapsed_ms();

        // Close any open mute span while there is still a microphone to have muted. Left
        // open, it would be lost.
        if self.is_muted() {
            let _ = self.set_muted(false);
        }

        if let Some(mic) = self.mic.take() {
            mic.retire();
        }

        // The commit delay deliberately stays where it is. What the microphone captured
        // in the last minute is still inside the scrub window and still erasable, and
        // dropping the delay to zero would commit all of it to disk on the next tick —
        // taking the scrub away at the exact moment someone is most likely to want it.
        self.shared
            .mixer
            .lock()
            .map_err(|_| poisoned())?
            .set_mic_present(false);

        // Opened rather than set, so a microphone that had already died keeps the start
        // it was given. The stretch began when the device stopped, not when the user
        // pressed the button that agreed with it.
        self.shared.open_no_microphone_span(at_ms)?;
        *self.mode.lock().map_err(|_| poisoned())? = Mode::ListenOnly;
        self.switched.store(true, Ordering::Relaxed);

        if let Ok(mut status) = self.shared.status.lock() {
            status.muted = false;
            // Nothing left for the other party's voice to bleed into.
            status.echo = None;
            // No microphone is open, which is now what the user asked for. A fault
            // reported against somebody's own press is noise.
            status.microphone_lost = false;
        }

        tracing::info!(
            "switched to listen-only mode {at_ms} ms in; the microphone is closed and \
             the file's left channel is silent from here"
        );
        Ok(Mode::ListenOnly)
    }

    /// Brings the tap back after a switch that could not be completed, leaving the
    /// recording as it was.
    fn restore_tap(
        &mut self,
        slot: &mut MutexGuard<'_, Option<WavWriter>>,
        stereo: bool,
        at_ms: i64,
    ) -> Result<()> {
        self.resume_file(slot, stereo)?;
        match HelperSource::start(self.target.clone()) {
            Ok(tap) => {
                self.system = Some(spawn_system_reader(
                    tap,
                    self.sample_rate,
                    Arc::clone(&self.shared),
                )?);
            }
            Err(error) => {
                tracing::error!(
                    "the system audio tap did not come back after an abandoned mode \
                     switch: {error}"
                );
                if let Ok(mut status) = self.shared.status.lock() {
                    status.system_audio_lost = true;
                }
            }
        }
        self.record_gap(at_ms)
    }

    /// Reopens the output file after a switch, padding the stretch during which nothing
    /// was being captured so that the file's length still matches the clock.
    ///
    /// The padding is the difference between how long the recording has been running and
    /// how much audio is in the file, so it covers both the deliberate gap and the last
    /// fraction of a second the readers had not delivered when the drain happened. Without
    /// it, the audio captured after the switch would be written where the gap belongs and
    /// every timestamp for the rest of the recording would sit early by its length.
    fn resume_file(
        &self,
        slot: &mut MutexGuard<'_, Option<WavWriter>>,
        stereo: bool,
    ) -> Result<()> {
        if stereo {
            promote_to_stereo(&self.path)?;
        }
        let mut writer = WavWriter::append(&self.path)?;

        let elapsed = self.elapsed_ms().max(0) as u64;
        let should_hold = elapsed * self.sample_rate as u64 / 1000;
        let missing = should_hold.saturating_sub(writer.frames_written());
        writer.write_silence(missing)?;
        writer.sync_header()?;

        **slot = Some(writer);
        Ok(())
    }

    /// Writes down the stretch the tap was down for, if it was down for any measurable
    /// time.
    fn record_gap(&self, from_ms: i64) -> Result<()> {
        let to_ms = self.elapsed_ms();
        if to_ms <= from_ms {
            return Ok(());
        }
        self.shared
            .system_gaps
            .lock()
            .map_err(|_| poisoned())?
            .push((from_ms, to_ms));
        tracing::warn!(
            "system audio was not captured between {from_ms} ms and {to_ms} ms while the \
             microphone was opened; the file carries silence there"
        );
        Ok(())
    }

    /// Ends the open stretch without a microphone, now that there is one.
    fn close_no_microphone_span(&self, at_ms: i64) -> Result<()> {
        self.shared.close_no_microphone_span(at_ms)
    }

    // ---- mute and scrub ---------------------------------------------------------

    /// Turns the microphone channel to zeros, or back on.
    ///
    /// Only meaningful while a microphone is open. The input device is never stopped or
    /// reopened — muting writes zeros, so the timeline stays continuous and macOS never
    /// re-prompts. Returns the new state.
    pub fn set_muted(&self, muted: bool) -> Result<bool> {
        if !self.mode().opens_microphone() {
            // Nothing to mute: no microphone is open.
            return Ok(false);
        }

        let now = self.elapsed_ms();
        {
            let mut mixer = self.shared.mixer.lock().map_err(|_| poisoned())?;
            if mixer.is_muted() == muted {
                return Ok(muted);
            }
            mixer.set_muted(muted);
        }

        let mut open = self.shared.mute_started_ms.lock().map_err(|_| poisoned())?;
        if muted {
            *open = Some(now);
        } else if let Some(start) = open.take() {
            // Record the span the moment it closes, so a crash mid-recording still
            // leaves every completed span accounted for.
            self.shared
                .mute_spans
                .lock()
                .map_err(|_| poisoned())?
                .push((start, now));
        }

        if let Ok(mut status) = self.shared.status.lock() {
            status.muted = muted;
        }
        Ok(muted)
    }

    pub fn is_muted(&self) -> bool {
        self.shared
            .mixer
            .lock()
            .map(|mixer| mixer.is_muted())
            .unwrap_or(false)
    }

    pub fn toggle_mute(&self) -> Result<bool> {
        let next = !self.is_muted();
        self.set_muted(next)
    }

    /// Erases microphone audio that has been captured but not yet committed to disk.
    ///
    /// Returns the number of samples erased. Nothing already written to the file is
    /// touched — this covers the window between speaking and the audio reaching disk.
    ///
    /// Gated on the file having a microphone channel rather than on the current mode: a
    /// recording that has just been switched *out* of conversation mode still holds up to
    /// a minute of microphone audio that has not reached disk, and that is exactly the
    /// audio someone closing their microphone is most likely to want gone.
    pub fn scrub_microphone(&self) -> Result<usize> {
        let erased = {
            let mut mixer = self.shared.mixer.lock().map_err(|_| poisoned())?;
            if mixer.channels() <= 1 {
                return Ok(0);
            }
            mixer.scrub_mic()
        };
        self.shared
            .scrubbed_samples
            .fetch_add(erased as u64, Ordering::Relaxed);
        tracing::info!("scrubbed {erased} microphone samples before they reached disk");
        Ok(erased)
    }

    pub fn scrubbed_samples(&self) -> u64 {
        self.shared.scrubbed_samples.load(Ordering::Relaxed)
    }

    /// Stops the recording and waits for the file to be finalised.
    pub fn stop(mut self) -> Result<RecordingOutcome> {
        // Close any mute span still open, so it is never lost by stopping while muted.
        if self.is_muted() {
            let _ = self.set_muted(false);
        }
        let ended_ms = self.elapsed_ms();
        self.shared.stop.store(true, Ordering::Relaxed);

        if let Some(system) = self.system.take() {
            system.retire();
        }
        if let Some(mic) = self.mic.take() {
            mic.retire();
        }

        let mut outcome = match self.writer.take() {
            Some(writer) => writer.join().unwrap_or_else(|_| {
                Err(AudioError::HelperFailed {
                    status: 0,
                    stderr: "the recording thread panicked; the audio written before that \
                             point is still on disk"
                        .to_string(),
                })
            })?,
            None => return Err(AudioError::HelperNoFormat),
        };

        outcome.mute_spans = self
            .shared
            .mute_spans
            .lock()
            .map(|spans| spans.clone())
            .unwrap_or_default();

        // Only worth writing down if the recording's channels were not what its mode
        // says throughout. A recording that stayed in one mode with both devices behaving
        // already says which mode it was, and marking the whole of a listen-only
        // transcript as having no microphone would tell the reader nothing they cannot
        // see.
        //
        // A microphone that died counts as much as a press. The mode never moved, so the
        // event still says `conversation` and the file is still stereo — and without the
        // span the silent left channel reads as somebody sitting quietly through their
        // own meeting.
        let marked = self.switched.load(Ordering::Relaxed)
            || self.shared.microphone_ever_lost.load(Ordering::Relaxed);
        if marked {
            let _ = self.close_no_microphone_span(ended_ms);
            outcome.no_microphone_spans = self
                .shared
                .no_microphone_spans
                .lock()
                .map(|spans| spans.clone())
                .unwrap_or_default();
            outcome.system_gaps = self
                .shared
                .system_gaps
                .lock()
                .map(|spans| spans.clone())
                .unwrap_or_default();
        }
        Ok(outcome)
    }
}

impl Drop for Recording {
    /// If a session is dropped without `stop`, the threads still wind down and the file
    /// is still finalised. A recording is never lost just because nobody asked politely.
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(system) = self.system.take() {
            system.retire();
        }
        if let Some(mic) = self.mic.take() {
            mic.retire();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn poisoned() -> AudioError {
    AudioError::HelperFailed {
        status: 0,
        stderr: "the recorder's state was left inconsistent by an earlier panic".to_string(),
    }
}

fn spawn_system_reader(
    mut system: HelperSource,
    target_rate: u32,
    shared: Arc<Shared>,
) -> Result<Reader> {
    let channels = system.format().channels;
    let tap_rate = system.format().sample_rate;
    let retire = Arc::new(AtomicBool::new(false));
    let retire_flag = Arc::clone(&retire);

    let handle = std::thread::Builder::new()
        .name("hearsay-read-system".into())
        .spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) && !retire_flag.load(Ordering::Relaxed) {
                match system.next_chunk_timeout(POLL_INTERVAL) {
                    Chunk::Samples(samples) => {
                        // The tap delivers the machine's stereo output. That pair is one
                        // voice — "everyone else" — so it folds to a single channel
                        // before being written. This is not mixing mic and system
                        // together; those never meet.
                        let mono = downmix_to_mono(&samples, channels);
                        // A tap restarted by a mode switch can come back at a different
                        // rate from the one the file was opened at.
                        let aligned = resample_mono(&mono, tap_rate, target_rate);
                        if let Ok(mut mixer) = shared.mixer.lock() {
                            mixer.push(Channel::System, &aligned);
                        }
                        shared.system_buffers.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut status) = shared.status.lock() {
                            if !status.has_audio && aligned.iter().any(|s| *s != 0.0) {
                                status.has_audio = true;
                            }
                            status.silent_while_audio_playing = system.is_silently_failing();
                            status.others_playing = system.others_playing();
                        }
                    }
                    Chunk::Idle => {
                        if let Ok(mut status) = shared.status.lock() {
                            status.silent_while_audio_playing = system.is_silently_failing();
                            status.others_playing = system.others_playing();
                        }
                    }
                    Chunk::Finished => break,
                }
            }
            let _ = system.stop();
        })
        .map_err(AudioError::Io)?;

    Ok(Reader { handle, retire })
}

fn spawn_mic_reader(mut mic: MicSource, target_rate: u32, shared: Arc<Shared>) -> Result<Reader> {
    let mic_rate = mic.format().sample_rate;
    let retire = Arc::new(AtomicBool::new(false));
    let retire_flag = Arc::clone(&retire);

    let handle = std::thread::Builder::new()
        .name("hearsay-read-mic".into())
        .spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) && !retire_flag.load(Ordering::Relaxed) {
                match mic.next_chunk_timeout(POLL_INTERVAL) {
                    Chunk::Samples(samples) => {
                        // Both channels must be at the output file's rate or they drift
                        // apart over the length of a meeting.
                        let aligned = resample_mono(&samples, mic_rate, target_rate);
                        let heard = aligned.iter().any(|s| *s != 0.0);

                        shared.mic_buffers.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut mixer) = shared.mixer.lock() {
                            mixer.push(Channel::Mic, &aligned);
                        }
                        if heard {
                            if let Ok(mut status) = shared.status.lock() {
                                status.has_mic_audio = true;
                            }
                        }
                    }
                    Chunk::Idle => {}
                    Chunk::Finished => break,
                }
            }
            let _ = mic.stop();
        })
        .map_err(AudioError::Io)?;

    Ok(Reader { handle, retire })
}

/// Frames in which every channel was zero.
///
/// Counted per frame rather than per sample so the figure means the same thing in mono
/// and in stereo: in `conversation` the microphone channel is legitimately zero while
/// nobody is speaking, and counting samples would report half of every such recording as
/// silence.
fn count_silent_frames(samples: &[f32], channels: usize) -> u64 {
    let channels = channels.max(1);
    samples
        .chunks(channels)
        .filter(|frame| frame.iter().all(|sample| *sample == 0.0))
        .count() as u64
}

/// Where the meter sits after one tick, given where it sat before and the loudest sample
/// that arrived during it.
fn meter_level(previous: f32, arrival: f32) -> f32 {
    let fallen = previous * METER_FALL_PER_TICK;
    let level = arrival.max(fallen);
    if level < METER_FLOOR {
        0.0
    } else {
        level
    }
}

/// Commits elapsed frames to the WAV on a wall clock.
fn spawn_writer(
    shared: Arc<Shared>,
    started: Instant,
    sample_rate: u32,
) -> Result<JoinHandle<Result<RecordingOutcome>>> {
    let rate = sample_rate.max(1) as u64;

    std::thread::Builder::new()
        .name("hearsay-write".into())
        .spawn(move || {
            let mut produced_audio = false;
            let mut silent_frames = 0u64;
            let mut next_echo_check = FIRST_ECHO_CHECK;
            let mut warned_about_drops = false;
            let mut warned_about_stalled_mic = false;
            let mut declared_mic_lost = false;
            let mut mic_meter = 0.0f32;
            let mut system_meter = 0.0f32;
            let mut system_silent_seconds = 0.0f64;
            let mut mic_silent_seconds = 0.0f64;
            let mut system_stalled_seconds = 0.0f64;
            let mut mic_stalled_seconds = 0.0f64;
            let mut last_mic_buffers = 0u64;
            let mut last_system_buffers = 0u64;

            loop {
                let stopping = shared.stop.load(Ordering::Relaxed);
                let elapsed = started.elapsed();

                // The file lock is held for the whole tick, and the mixer is taken inside
                // it. A mode switch takes the two in the same order, which is what stops
                // one landing between reading the file's position and appending to it.
                {
                    let mut slot = shared.writer.lock().map_err(|_| poisoned())?;
                    if let Some(writer) = slot.as_mut() {
                        let format = writer.format();

                        // How many frames should exist by now, if the file matched real
                        // time — minus the commit delay, which is deliberately not
                        // committed yet. Read from the mixer rather than captured,
                        // because a switch to conversation raises it from zero.
                        let delay_frames = shared
                            .mixer
                            .lock()
                            .map(|mixer| mixer.delay_frames())
                            .unwrap_or(0);
                        let elapsed_frames =
                            (elapsed.as_millis() as u64).saturating_mul(rate) / 1000;
                        let target = elapsed_frames.saturating_sub(delay_frames as u64);
                        let due = target.saturating_sub(writer.frames_written()) as usize;

                        if due > 0 {
                            // Never take more than has aged past the delay, or the scrub
                            // window would silently shrink under a slow reader.
                            let samples = match shared.mixer.lock() {
                                Ok(mut mixer) => {
                                    let ready = mixer.committable_frames().min(due);
                                    if ready > 0 { mixer.take(ready) } else { Vec::new() }
                                }
                                Err(_) => Vec::new(),
                            };

                            if !samples.is_empty() {
                                if samples.iter().any(|sample| *sample != 0.0) {
                                    produced_audio = true;
                                }
                                silent_frames +=
                                    count_silent_frames(&samples, format.channels as usize);
                                writer.write_samples(&samples)?;

                                // Keep the tail for echo analysis. Only stereo has two
                                // channels to correlate, so a listen-only stretch never
                                // accumulates anything.
                                if format.channels >= 2 {
                                    if let Ok(mut analysis) = shared.analysis.lock() {
                                        analysis.extend_from_slice(&samples);
                                        let cap = ANALYSIS_SECONDS * rate as usize * 2;
                                        if analysis.len() > cap {
                                            let excess = analysis.len() - cap;
                                            analysis.drain(..excess);
                                        }
                                    }
                                }

                                if let Ok(mut status) = shared.status.lock() {
                                    status.frames_written = writer.frames_written();
                                }
                            }
                        }
                    }
                }

                // Dropped audio is the one loss that leaves no trace in the file: the
                // frames are simply not there, and nothing downstream can tell they were
                // ever captured. Counting them is useless unless somebody is told.
                let (dropped_frames, stereo, mic_present, (mic_arrival, system_arrival)) =
                    shared
                        .mixer
                        .lock()
                        .map(|mut mixer| {
                            (
                                mixer.dropped_frames(),
                                mixer.channels() >= 2,
                                // Whether anything is *feeding* the mic channel, which is
                                // not the same question as whether the file has one. A
                                // file stays stereo for good once it has been widened,
                                // and the microphone can be closed again afterwards.
                                mixer.mic_present(),
                                // Read every tick, not only the ticks that commit — a
                                // recording holding its first minute back for the scrub
                                // still has to show that audio is arriving.
                                mixer.take_arrival_peaks(),
                            )
                        })
                        .unwrap_or((0, false, false, (0.0, 0.0)));
                // `rate` is clamped to at least 1 where it is bound, so this cannot divide by zero.
                let dropped_ms = dropped_frames * 1000 / rate;
                let losing_audio = dropped_ms >= DROPPED_AUDIO_ALARM_MS;

                if losing_audio && !warned_about_drops {
                    warned_about_drops = true;
                    tracing::warn!(
                        "dropped {dropped_ms} ms of captured audio — the writer is not \
                         keeping up, and the dropped stretches will be missing from the \
                         recording with no marker"
                    );
                }

                mic_meter = meter_level(mic_meter, mic_arrival);
                system_meter = meter_level(system_meter, system_arrival);

                // Measured from what arrived this tick, not from the smoothed meter: the
                // meter falls gradually by design, and a decaying tail would keep
                // resetting the count and hide a tap that had already stopped.
                let tick = WRITE_INTERVAL.as_secs_f64();
                let mic_buffers = shared.mic_buffers.load(Ordering::Relaxed);
                let system_buffers = shared.system_buffers.load(Ordering::Relaxed);
                // For the microphone this is conclusive: an open input device delivers
                // buffers at a fixed rate whatever the room is doing. For the tap it is
                // not, because a process tap delivers nothing at all while the app it
                // follows is quiet — which is why the corroborated verdict has to come
                // from the helper, the only party that checks whether the target was
                // actually playing.
                let system_stalled = system_buffers == last_system_buffers;
                // Gated on a microphone being open, not on the file being stereo. After a
                // deliberate switch down the file is still stereo and no buffers are
                // arriving because nobody is sending any — reading that as a stalled
                // device reported a fault against the user's own press.
                let mic_stalled = mic_present && mic_buffers == last_mic_buffers;
                last_system_buffers = system_buffers;
                last_mic_buffers = mic_buffers;

                if system_arrival > 0.0 {
                    system_silent_seconds = 0.0;
                } else {
                    system_silent_seconds += tick;
                }
                if system_stalled {
                    system_stalled_seconds += tick;
                } else {
                    system_stalled_seconds = 0.0;
                }
                if mic_stalled {
                    mic_stalled_seconds += tick;
                } else {
                    mic_stalled_seconds = 0.0;
                }

                // A quiet tap must not be waited on either, and this is the one that
                // fires in ordinary use. A process tap delivers no buffers at all while
                // the app it follows is quiet, so the system channel stops growing at
                // every pause in the conversation — and a frame is only committable once
                // both sides of it exist. Left unpadded the file freezes through every
                // silence, and once the microphone's backlog fills, the user's own voice
                // is evicted frame for frame with nothing in the transcript to say so. A
                // tap quiet for a whole meeting freezes the file at exactly the backlog
                // cap and the rest of the recording is lost.
                //
                // Deliberately silent: this is not a fault and nothing is reported. A tap
                // that has genuinely died is a separate verdict, and it needs the helper's
                // corroboration that the target was actually playing — the padding here
                // must not wait for that, because the audio is being evicted now.
                if system_stalled_seconds >= SYSTEM_STALL_GRACE {
                    if let Ok(mut mixer) = shared.mixer.lock() {
                        mixer.pad_system_to_mic();
                    }
                }

                // A microphone that has stopped delivering must not be waited on. The
                // mixer commits a frame only once both sides of it exist, so a stalled
                // input device holds the *system* channel back with it: the file stops
                // growing, and a second later every system frame captured after that is
                // evicted from the backlog and lost with no marker in the transcript.
                // Padding the gap with zeros releases the system channel, and puts the
                // zeros where the missing audio belongs so the two stay aligned if the
                // device comes back.
                if mic_stalled_seconds >= MIC_STALL_GRACE {
                    if let Ok(mut mixer) = shared.mixer.lock() {
                        mixer.pad_mic_to_system();
                    }
                    if !warned_about_stalled_mic {
                        warned_about_stalled_mic = true;
                        tracing::warn!(
                            "the microphone has delivered nothing for {:.1} s; the file has \
                             stopped waiting on it, and the left channel carries silence \
                             until it comes back. System audio is unaffected",
                            mic_stalled_seconds
                        );
                    }
                }

                // The verdict, and the marker in the transcript. Kept apart from the
                // padding above because they answer different questions: releasing the
                // file is cheap and reversible and needs only a suspicion, while telling
                // somebody their microphone failed — and writing a stretch of their
                // meeting off as unheard — is an assertion that a hiccup does not support.
                //
                // The stretch starts where the audio stopped, not where the verdict was
                // reached. Everything captured before the stall is still in the mixer's
                // queue and still reaches the file, so the moment the buffers stopped is
                // the honest boundary.
                if mic_stalled_seconds >= MIC_LOST_AFTER && !declared_mic_lost {
                    declared_mic_lost = true;
                    shared.microphone_ever_lost.store(true, Ordering::Relaxed);
                    let began_ms = (elapsed.as_millis() as i64
                        - (mic_stalled_seconds * 1000.0) as i64)
                        .max(0);
                    let _ = shared.open_no_microphone_span(began_ms);
                    if let Ok(mut status) = shared.status.lock() {
                        status.microphone_lost = true;
                    }
                    tracing::error!(
                        "the microphone has delivered nothing for {mic_stalled_seconds:.1} s \
                         and is being treated as gone. The recording continues with system \
                         audio; the stretch from {began_ms} ms is marked as having no \
                         microphone"
                    );
                } else if declared_mic_lost && mic_present && !mic_stalled {
                    // Delivering again. Gated on a microphone actually being open, so a
                    // deliberate switch down does not read as a recovery and close a
                    // stretch that is still running.
                    //
                    // The stretch it missed stays written down; only the live alarm
                    // clears. A warning that cannot go away is one people learn to
                    // ignore, and this one has to still mean something next time.
                    declared_mic_lost = false;
                    warned_about_stalled_mic = false;
                    let at_ms = elapsed.as_millis() as i64;
                    let _ = shared.close_no_microphone_span(at_ms);
                    if let Ok(mut status) = shared.status.lock() {
                        status.microphone_lost = false;
                    }
                    tracing::info!(
                        "the microphone is delivering again {at_ms} ms in; the stretch \
                         without one has been written down"
                    );
                }
                // Only counted while a microphone is actually open. With no microphone
                // there is nothing to be silent, and counting anyway would report a fault
                // against a mode whose whole promise is that the mic is closed.
                if mic_present {
                    if mic_arrival > 0.0 {
                        mic_silent_seconds = 0.0;
                    } else {
                        mic_silent_seconds += tick;
                    }
                } else {
                    mic_silent_seconds = 0.0;
                }

                if let Ok(mut status) = shared.status.lock() {
                    status.elapsed_ms = elapsed.as_millis() as u64;
                    status.peak = mic_meter.max(system_meter);
                    status.mic_peak = mic_meter;
                    status.system_peak = system_meter;
                    status.dropped_ms = dropped_ms;
                    status.losing_audio = losing_audio;
                    status.system_silent_seconds = system_silent_seconds;
                    status.mic_silent_seconds = mic_silent_seconds;
                    status.system_stalled_seconds = system_stalled_seconds;
                    status.mic_stalled_seconds = mic_stalled_seconds;
                }

                // A switch to conversation asks for the check to come round again soon:
                // someone who has just opened their microphone is exactly who the
                // headphones banner is for.
                if shared.recheck_echo.swap(false, Ordering::Relaxed) {
                    next_echo_check = elapsed + FIRST_ECHO_CHECK;
                }

                if stereo && elapsed >= next_echo_check {
                    next_echo_check = elapsed + ECHO_CHECK_INTERVAL;
                    let window = shared
                        .analysis
                        .lock()
                        .map(|analysis| analysis.clone())
                        .unwrap_or_default();

                    if !window.is_empty() {
                        let (mic, system) = split_stereo(&window);
                        let found = detect_bleed(&mic, &system, rate as u32);
                        if let Some(found) = found {
                            tracing::warn!(
                                "system audio is bleeding into the microphone \
                                 ({} ms lag, correlation {:.2}) — headphones would fix it",
                                found.lag_ms,
                                found.correlation
                            );
                        }
                        if let Ok(mut status) = shared.status.lock() {
                            // Sticky: once seen, the banner stays until the recording
                            // ends. An echo that comes and goes is still an echo, and a
                            // banner that flickers is one the user learns to ignore.
                            if status.echo.is_none() {
                                status.echo = found;
                            }
                        }
                    }
                }

                if stopping {
                    break;
                }
                std::thread::sleep(WRITE_INTERVAL);
            }

            // Flush the held-back window. Recording has stopped, so there is no later
            // audio for the scrub to protect — and anything still buffered was captured
            // and not erased, so it belongs in the file.
            let mut slot = shared.writer.lock().map_err(|_| poisoned())?;
            let mut writer = slot.take().ok_or_else(poisoned)?;

            let remaining = shared
                .mixer
                .lock()
                .map(|mixer| mixer.pending_frames())
                .unwrap_or(0);
            if remaining > 0 {
                let samples = match shared.mixer.lock() {
                    Ok(mut mixer) => mixer.take(remaining),
                    Err(_) => Vec::new(),
                };
                if !samples.is_empty() {
                    if samples.iter().any(|s| *s != 0.0) {
                        produced_audio = true;
                    }
                    silent_frames +=
                        count_silent_frames(&samples, writer.format().channels as usize);
                    writer.write_samples(&samples)?;
                }
            }

            writer.finalize()?;

            let dropped_frames = shared
                .mixer
                .lock()
                .map(|mixer| mixer.dropped_frames())
                .unwrap_or(0);

            Ok(RecordingOutcome {
                path: writer.path().to_path_buf(),
                frames: writer.frames_written(),
                duration_ms: writer.duration_ms(),
                // From the file, not from how the recording started: a session that
                // gained a microphone is stereo from that point on.
                format: writer.format(),
                produced_audio,
                silent_frames,
                mute_spans: Vec::new(),
                no_microphone_spans: Vec::new(),
                system_gaps: Vec::new(),
                dropped_frames,
            })
        })
        .map_err(AudioError::Io)
}

#[cfg(test)]
mod status_contract {
    use super::RecordingStatus;

    /// The UI reads these by name off the serialized status, and TypeScript cannot check
    /// that they exist — a renamed field compiles cleanly on both sides and silently
    /// leaves a warning banner permanently switched off, which is exactly the class of
    /// fault this whole area is meant to prevent.
    #[test]
    fn the_fields_the_warning_banners_read_are_all_serialized() {
        let json = serde_json::to_value(RecordingStatus::default())
            .expect("the live status has to serialize");
        let object = json.as_object().expect("status serializes as an object");

        for field in [
            "has_audio",
            "silent_while_audio_playing",
            "others_playing",
            "system_silent_seconds",
            "mic_silent_seconds",
            "system_stalled_seconds",
            "mic_stalled_seconds",
            "microphone_lost",
            "mic_peak",
            "system_peak",
            "losing_audio",
            "dropped_ms",
        ] {
            assert!(
                object.contains_key(field),
                "`{field}` is read by the UI but is not in the serialized status"
            );
        }
    }
}

#[cfg(test)]
mod silence_accounting {
    use super::count_silent_frames;

    /// Per frame, not per sample. In conversation the mic channel is legitimately zero
    /// while nobody is talking, and counting samples would call half of every such
    /// recording silence.
    #[test]
    fn a_stereo_frame_with_one_live_channel_is_not_silent() {
        // Mic silent, system audible — somebody else is talking.
        let samples = [0.0, 0.4, 0.0, 0.5, 0.0, 0.6];
        assert_eq!(count_silent_frames(&samples, 2), 0);
    }

    #[test]
    fn only_frames_that_are_zero_throughout_are_counted() {
        let samples = [0.0, 0.0, 0.0, 0.2, 0.0, 0.0];
        assert_eq!(count_silent_frames(&samples, 2), 2);
    }

    #[test]
    fn mono_counts_every_zero_sample() {
        assert_eq!(count_silent_frames(&[0.0, 0.1, 0.0, 0.0], 1), 3);
    }

    /// A malformed channel count must not divide by zero or lose the frames.
    #[test]
    fn a_zero_channel_count_is_treated_as_mono() {
        assert_eq!(count_silent_frames(&[0.0, 0.0], 0), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The meter has to answer loud audio at once. A meter that ramped up would
    /// understate the first second of every recording.
    #[test]
    fn the_meter_rises_the_moment_audio_arrives() {
        assert_eq!(meter_level(0.0, 0.8), 0.8);
        assert_eq!(meter_level(0.2, 0.8), 0.8);
    }

    /// Between two chunks the meter has to hold rather than blink, or the UI — which
    /// samples it five times slower than the writer ticks — catches the blink and reads
    /// as audio coming and going.
    #[test]
    fn the_meter_holds_through_a_tick_with_nothing_in_it() {
        let held = meter_level(0.8, 0.0);
        assert!(held > 0.4, "fell to {held} in one tick, which the UI would see as a gap");
    }

    /// The other half of the bargain: holding is only acceptable if a tap that dies
    /// still goes dark quickly. Anything slower and the meter would vouch for audio that
    /// stopped arriving.
    #[test]
    fn the_meter_goes_dark_about_a_second_after_the_audio_stops() {
        let mut level = 1.0;
        for _ in 0..(1000 / WRITE_INTERVAL.as_millis()) {
            level = meter_level(level, 0.0);
        }
        assert!(level < 0.01, "still reading {level} a second after the audio stopped");

        for _ in 0..20 {
            level = meter_level(level, 0.0);
        }
        assert_eq!(level, 0.0, "the decay has to reach zero, not approach it");
    }

    /// Not a behavioural test so much as a standing assertion about the shape of the
    /// code: listen-only must not be able to reach a microphone.
    #[test]
    fn listen_only_declares_one_channel_and_no_microphone() {
        assert_eq!(Mode::ListenOnly.channel_count(), 1);
        assert!(!Mode::ListenOnly.opens_microphone());
    }

    #[test]
    fn conversation_declares_two_channels() {
        assert_eq!(Mode::Conversation.channel_count(), 2);
        assert!(Mode::Conversation.opens_microphone());
    }

    fn outcome_with(channels: u16) -> RecordingOutcome {
        RecordingOutcome {
            path: PathBuf::from("/tmp/example.wav"),
            frames: 48_000,
            duration_ms: 1_000,
            format: AudioFormat::new(48_000, channels),
            produced_audio: true,
            silent_frames: 0,
            mute_spans: Vec::new(),
            no_microphone_spans: Vec::new(),
            system_gaps: Vec::new(),
            dropped_frames: 0,
        }
    }

    fn shared_for_test() -> Arc<Shared> {
        Arc::new(Shared {
            mixer: Mutex::new(Mixer::new(48_000, 2)),
            writer: Mutex::new(None),
            status: Mutex::new(RecordingStatus::default()),
            mute_spans: Mutex::new(Vec::new()),
            mute_started_ms: Mutex::new(None),
            no_microphone_spans: Mutex::new(Vec::new()),
            mic_closed_since: Mutex::new(None),
            system_gaps: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            recheck_echo: AtomicBool::new(false),
            scrubbed_samples: AtomicU64::new(0),
            mic_buffers: AtomicU64::new(0),
            system_buffers: AtomicU64::new(0),
            microphone_ever_lost: AtomicBool::new(false),
            analysis: Mutex::new(Vec::new()),
        })
    }

    fn spans(shared: &Shared) -> Vec<Span> {
        shared
            .no_microphone_spans
            .lock()
            .expect("the spans are readable")
            .clone()
    }

    #[test]
    fn a_stretch_without_a_microphone_is_written_down_when_it_closes() {
        let shared = shared_for_test();
        shared.open_no_microphone_span(1_000).expect("opens");
        assert!(spans(&shared).is_empty(), "nothing is recorded until it closes");

        shared.close_no_microphone_span(5_000).expect("closes");
        assert_eq!(spans(&shared), vec![(1_000, 5_000)]);
    }

    /// The sequence this guards: the microphone dies, and a few seconds later the user
    /// presses listen-only, agreeing with what already happened. Setting the start rather
    /// than opening it would move it forward to the press and leave the seconds the
    /// device was already dead unmarked — which is the reading §8 forbids, a gap whose
    /// cause is missing reading as a choice.
    #[test]
    fn a_stretch_already_open_keeps_the_start_it_was_given() {
        let shared = shared_for_test();
        shared.open_no_microphone_span(1_000).expect("opens");
        shared.open_no_microphone_span(4_000).expect("stays open");

        shared.close_no_microphone_span(9_000).expect("closes");
        assert_eq!(spans(&shared), vec![(1_000, 9_000)]);
    }

    #[test]
    fn closing_a_stretch_that_was_never_open_records_nothing() {
        let shared = shared_for_test();
        shared.close_no_microphone_span(5_000).expect("closes");
        assert!(spans(&shared).is_empty());
    }

    /// A microphone that dies and recovers leaves one closed stretch, and a later death
    /// opens another rather than extending the first.
    #[test]
    fn a_microphone_that_dies_twice_leaves_two_stretches() {
        let shared = shared_for_test();
        shared.open_no_microphone_span(1_000).expect("opens");
        shared.close_no_microphone_span(3_000).expect("closes");
        shared.open_no_microphone_span(8_000).expect("opens again");
        shared.close_no_microphone_span(9_500).expect("closes again");

        assert_eq!(spans(&shared), vec![(1_000, 3_000), (8_000, 9_500)]);
    }

    /// The file stops waiting on a stalled microphone before the recording is willing to
    /// say it has failed. Releasing the file is cheap and reversible; the claim is not.
    #[test]
    fn the_file_stops_waiting_before_the_microphone_is_declared_gone() {
        assert!(
            MIC_STALL_GRACE < MIC_LOST_AFTER,
            "declaring the microphone gone before the file stops waiting on it would \
             warn about a loss that was still happening"
        );
    }

    /// The invariant the whole fix rests on. The system queue holds the commit delay plus
    /// `BACKLOG_SLACK_SECONDS`, and starts evicting captured audio the moment it goes
    /// over — so a grace longer than that slack would be paid for in exactly the dropped
    /// system audio this exists to prevent, silently and with no marker in the transcript.
    ///
    /// One writer tick of headroom, because the padding takes effect on the tick after
    /// the one that measured the stall.
    #[test]
    fn the_grace_is_shorter_than_the_backlog_can_absorb() {
        let tick = WRITE_INTERVAL.as_secs_f64();
        assert!(
            MIC_STALL_GRACE + tick < crate::mixer::BACKLOG_SLACK_SECONDS as f64,
            "a {MIC_STALL_GRACE} s grace plus a {tick} s tick does not fit inside {} s \
             of backlog slack; system audio would be dropped before the file was released",
            crate::mixer::BACKLOG_SLACK_SECONDS
        );
    }

    /// The trap this guards: a recording that gained a microphone and then closed it
    /// again ends in listen-only while its file is stereo for good. Transcribing that as
    /// one mono channel reads the left channel as the whole recording, which is silence
    /// where the meeting was.
    #[test]
    fn the_file_decides_how_a_recording_is_transcribed() {
        assert_eq!(outcome_with(2).layout_mode(), Mode::Conversation);
        assert_eq!(outcome_with(1).layout_mode(), Mode::ListenOnly);
    }
}
