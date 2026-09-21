//! Keeping two independent capture devices aligned in one file.
//!
//! The microphone and the system tap are separate devices with separate clocks, and
//! neither is a usable master clock on its own: the tap stops producing entirely when
//! the output device goes quiet, and the microphone stops if it is unplugged. Using
//! either as the timebase would make a pause in one channel silently compress the other.
//!
//! So **wall-clock time is the master**. Every tick the writer asks for exactly as many
//! frames as have elapsed since recording started, and each channel supplies what it has
//! — padded with true zeros where it has nothing. The file's duration therefore always
//! matches real elapsed time, and a sample at position T in the left channel was
//! captured at the same moment as position T in the right.

use std::collections::VecDeque;

/// Slack above the commit delay before the oldest audio is dropped.
///
/// Two devices at a nominal 48 kHz still drift by a few samples per minute. Without a
/// cap, the faster one's backlog grows for the length of the meeting and its channel
/// ends up increasingly delayed. One second is far beyond any legitimate scheduling
/// jitter and far below anything a listener would notice being trimmed.
pub(crate) const BACKLOG_SLACK_SECONDS: f32 = 1.0;

/// How long microphone audio waits before it is committed to disk.
///
/// This is the window the retroactive scrub can reach back into: press ⌘⇧X and
/// everything still inside it is erased before it ever reaches the file. The mute button
/// only helps someone who thought to press it in advance; this is what covers the side
/// conversation you only realised was sensitive after it started.
///
/// **Both** channels are held for this long, not just the microphone. Committing the
/// system channel immediately and the microphone a minute later would put them a minute
/// out of step in the finished file, and every timestamp — and the speaker attribution
/// that rests on it — would be wrong.
pub const SCRUB_WINDOW_SECONDS: u32 = 60;

/// Which channel a buffer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Left. The user's microphone. Only present in conversation mode.
    Mic,
    /// Right in conversation mode, the only channel in listen-only mode.
    System,
}

/// Buffers both channels and emits interleaved frames on demand.
pub struct Mixer {
    mic: VecDeque<f32>,
    system: VecDeque<f32>,
    sample_rate: u32,
    channels: u16,
    max_backlog: usize,
    /// Frames held back from the writer so the scrub has something to erase.
    delay_frames: usize,
    /// Whether a microphone is currently feeding [`Channel::Mic`].
    ///
    /// Separate from `channels`, which describes the *file*. Once a recording has been
    /// upgraded to conversation its file is stereo for good, but the microphone can be
    /// closed again afterwards — and a channel nobody is filling must not be waited on,
    /// or `committable_frames` would return zero for the rest of the recording and the
    /// file would stop growing.
    mic_present: bool,
    /// While true, microphone samples are replaced by zeros on the way in.
    ///
    /// Deliberately applied here rather than by stopping the device: the input stream
    /// keeps running, so there is no reopen, no permission re-prompt, and no gap in the
    /// timeline — just zeros. See `CLAUDE.md` §5.
    muted: bool,
    dropped_frames: u64,
    /// Loudest microphone sample accepted since the meter last read it.
    arrival_peak_mic: f32,
    /// Loudest system sample accepted since the meter last read it.
    arrival_peak_system: f32,
}

impl Mixer {
    /// A mixer that commits audio as soon as it arrives. Used in listen-only mode, where
    /// there is no microphone and therefore nothing to scrub — so the file on disk stays
    /// current instead of trailing a minute behind.
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self::with_delay(sample_rate, channels, 0)
    }

    /// A mixer that holds `delay_frames` frames back from the writer.
    pub fn with_delay(sample_rate: u32, channels: u16, delay_frames: usize) -> Self {
        let slack = (sample_rate as f32 * BACKLOG_SLACK_SECONDS) as usize;
        Self {
            mic: VecDeque::new(),
            system: VecDeque::new(),
            sample_rate,
            channels,
            max_backlog: (delay_frames + slack).max(1),
            delay_frames,
            mic_present: channels > 1,
            muted: false,
            dropped_frames: 0,
            arrival_peak_mic: 0.0,
            arrival_peak_system: 0.0,
        }
    }

    /// Frames the scrub can still reach.
    pub fn delay_frames(&self) -> usize {
        self.delay_frames
    }

    /// Widens the output from one channel to two, for a recording being upgraded from
    /// listen-only to conversation mid-session.
    ///
    /// Only ever called with both queues already drained, so the first stereo frame
    /// pairs microphone audio and system audio captured at the same instant. Widening
    /// with a backlog on either side would offset the two channels by the size of that
    /// backlog for the rest of the recording, and every timestamp after the switch —
    /// along with the speaker attribution resting on it — would be wrong.
    pub fn set_channels(&mut self, channels: u16) {
        self.channels = channels;
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Says whether a microphone is feeding the mic channel.
    ///
    /// Set false when the microphone is closed mid-recording: the queue keeps whatever it
    /// still holds — that audio was captured and is still inside the scrub window — and
    /// once it runs dry [`Mixer::take`] pads the channel with true zeros.
    pub fn set_mic_present(&mut self, present: bool) {
        self.mic_present = present;
    }

    pub fn mic_present(&self) -> bool {
        self.mic_present
    }

    /// Changes how long audio is held back before it can be committed.
    ///
    /// Raised from zero when a listen-only recording gains a microphone, because from
    /// that moment there is something for the retroactive scrub to erase. The backlog cap
    /// moves with it: leaving it at the old value would have the mixer trim the very
    /// audio the new delay is asking it to hold, and report it as dropped.
    pub fn set_delay_frames(&mut self, delay_frames: usize) {
        self.delay_frames = delay_frames;
        let slack = (self.sample_rate as f32 * BACKLOG_SLACK_SECONDS) as usize;
        self.max_backlog = (delay_frames + slack).max(1);
    }

    /// Empties both queues and returns everything they held as interleaved frames.
    ///
    /// Used at a mode switch, where the file's channel count is about to change and
    /// nothing may be left buffered across the boundary.
    pub fn drain(&mut self) -> Vec<f32> {
        let frames = self.pending_frames();
        self.take(frames)
    }

    /// Frames old enough to commit — everything buffered beyond the delay.
    ///
    /// In conversation mode this is the shorter of the two channels: a frame is only
    /// committable once both sides of it exist, or they would drift apart.
    pub fn committable_frames(&self) -> usize {
        let buffered = if self.channels <= 1 || !self.mic_present {
            self.system.len()
        } else {
            self.mic.len().min(self.system.len())
        };
        buffered.saturating_sub(self.delay_frames)
    }

    /// Everything still buffered, ignoring the delay. Used to flush at the end of a
    /// recording, where there is no later audio for the scrub to protect.
    pub fn pending_frames(&self) -> usize {
        if self.channels <= 1 {
            self.system.len()
        } else {
            self.mic.len().max(self.system.len())
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// Frames discarded because a channel ran too far ahead of the clock.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// The loudest sample each channel has accepted since this was last called, as
    /// `(mic, system)`, and resets both.
    ///
    /// This is the level meter's only honest source. Reading the meter off committed
    /// frames instead leaves it dead for the whole of [`SCRUB_WINDOW_SECONDS`] at the
    /// start of a conversation recording, which looks exactly like the failure
    /// `CLAUDE.md` §3 warns about — a tap that runs, reports success, and captures
    /// nothing. The meter is the one instrument that separates those two, so it has to
    /// move when audio arrives, not when it reaches disk.
    ///
    /// Reset on read, so a channel that has gone quiet falls back to zero instead of
    /// holding its loudest moment for the rest of the meeting.
    pub fn take_arrival_peaks(&mut self) -> (f32, f32) {
        let peaks = (self.arrival_peak_mic, self.arrival_peak_system);
        self.arrival_peak_mic = 0.0;
        self.arrival_peak_system = 0.0;
        peaks
    }

    /// Accepts mono samples for one channel.
    pub fn push(&mut self, channel: Channel, samples: &[f32]) {
        let muted_mic = channel == Channel::Mic && self.muted;
        let queue = match channel {
            Channel::Mic => &mut self.mic,
            Channel::System => &mut self.system,
        };

        if muted_mic {
            // Zeros, not a skip: skipping would shorten the left channel and shift
            // everything after it out of alignment with the right.
            queue.extend(std::iter::repeat(0.0).take(samples.len()));
        } else {
            queue.extend(samples.iter().copied());
        }

        // Measured on the way in, and after muting, so the meter can report what is
        // reaching the file rather than what has already been committed to it. A muted
        // microphone reads as zero on purpose: a meter that moved with the user's voice
        // while their microphone was writing silence would tell them they are being
        // recorded when they are not.
        let loudest = if muted_mic {
            0.0
        } else {
            samples.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
        };
        let arrival = match channel {
            Channel::Mic => &mut self.arrival_peak_mic,
            Channel::System => &mut self.arrival_peak_system,
        };
        *arrival = arrival.max(loudest);

        if queue.len() > self.max_backlog {
            let excess = queue.len() - self.max_backlog;
            queue.drain(..excess);
            self.dropped_frames += excess as u64;
        }
    }

    /// Fills the microphone channel with zeros up to the system channel's length, and
    /// returns how many frames that took.
    ///
    /// For an input device that has stopped delivering while still nominally open: an
    /// interface unplugged mid-meeting, or AirPods that disconnected. Without this the
    /// whole recording stops dead rather than one channel. [`Mixer::committable_frames`]
    /// waits for both sides of every frame, so a microphone queue that never grows again
    /// holds the *system* channel back too — the file stops growing, and once the system
    /// backlog reaches `max_backlog` every frame after that is dropped. Dropped audio
    /// leaves no marker in the transcript, so a dead microphone would quietly take the
    /// rest of the meeting with it.
    ///
    /// **The zeros go in at the position the missing audio would have occupied**, which
    /// is why this is a queue operation and not a flag saying "stop waiting". Simply not
    /// waiting would let audio captured *after* the device recovered land where the gap
    /// belongs, leaving the left channel permanently ahead of the right for the rest of
    /// the recording and taking the speaker attribution resting on it along too. Padding
    /// keeps the two sample-aligned whether the device comes back or not.
    ///
    /// The system channel is the reference because wall-clock time is the master and both
    /// queues are fed at the same real-time rate, so in a healthy recording their lengths
    /// track each other.
    ///
    /// Deliberately does **not** touch the arrival peak. No audio arrived; a meter that
    /// moved for padding would report a dead microphone as a live one, which is the one
    /// reading §6 exists to prevent.
    pub fn pad_mic_to_system(&mut self) -> usize {
        // A microphone deliberately closed needs no padding: `mic_present` already frees
        // the system channel from waiting on it, and `take` pads an empty queue anyway.
        if self.channels <= 1 || !self.mic_present {
            return 0;
        }
        let target = self.system.len().min(self.max_backlog);
        let missing = target.saturating_sub(self.mic.len());
        self.mic.extend(std::iter::repeat(0.0).take(missing));
        missing
    }

    /// Fills the system channel with zeros up to the microphone's length, and returns how
    /// many frames that took.
    ///
    /// The mirror of [`Mixer::pad_mic_to_system`], and the commoner of the two by far. A
    /// process tap delivers **no buffers at all** while the app it follows is quiet — that
    /// is ordinary behaviour, not a fault — so the system queue stops growing every time
    /// the other side stops talking. [`Mixer::committable_frames`] waits for both sides of
    /// every frame, so without this the file stops growing through every pause in the
    /// conversation, and a second later the microphone's backlog reaches `max_backlog` and
    /// the user's own voice is evicted frame for frame. A tap that stays quiet for the
    /// whole meeting freezes the file at exactly `max_backlog` and the rest of the meeting
    /// is lost, with no marker in the transcript to say it happened.
    ///
    /// As on the microphone side, the zeros go in **at the position the missing audio
    /// would have occupied**, so audio captured after the tap speaks up again lands where
    /// it belongs rather than sliding forward over the silence. Silence is also the
    /// truthful content here: nothing was playing, so zeros are what was captured.
    ///
    /// The microphone is the reference because it is the channel still being fed at the
    /// wall-clock rate. With no microphone open there is nothing to measure against and
    /// nothing to release, so this does nothing.
    pub fn pad_system_to_mic(&mut self) -> usize {
        if self.channels <= 1 || !self.mic_present {
            return 0;
        }
        let target = self.mic.len().min(self.max_backlog);
        let missing = target.saturating_sub(self.system.len());
        self.system.extend(std::iter::repeat(0.0).take(missing));
        missing
    }

    /// Zeroes everything the microphone channel is still holding.
    ///
    /// This is the retroactive scrub. Audio captured within the last
    /// [`SCRUB_WINDOW_SECONDS`] but not yet committed to disk is erased in place,
    /// keeping the frame count — and therefore the alignment with the system channel —
    /// untouched. Anything already written to the file is beyond reach and is not
    /// touched; the window is the honest limit of what this can undo.
    pub fn scrub_mic(&mut self) -> usize {
        let count = self.mic.len();
        for sample in self.mic.iter_mut() {
            *sample = 0.0;
        }
        count
    }

    /// Removes and returns exactly `frames` frames of interleaved output.
    ///
    /// A channel with nothing buffered contributes silence. That is the correct
    /// reading — nobody was speaking, or nothing was playing — and it keeps the two
    /// channels sample-aligned no matter how the devices are behaving.
    pub fn take(&mut self, frames: usize) -> Vec<f32> {
        let channels = self.channels.max(1) as usize;
        let mut out = Vec::with_capacity(frames * channels);

        for _ in 0..frames {
            if channels == 1 {
                out.push(self.system.pop_front().unwrap_or(0.0));
            } else {
                // Left is the user, right is everyone else. Never mixed together.
                out.push(self.mic.pop_front().unwrap_or(0.0));
                out.push(self.system.pop_front().unwrap_or(0.0));
            }
        }
        out
    }

    /// Frames available on the shorter of the active channels.
    pub fn buffered_frames(&self) -> usize {
        if self.channels <= 1 || !self.mic_present {
            self.system.len()
        } else {
            self.mic.len().min(self.system.len())
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

/// Resamples mono audio by linear interpolation.
///
/// The microphone and the output device usually both run at 48 kHz, in which case this
/// is never called. When they differ, linear interpolation is well below the noise floor
/// of a speech recording, and the transcription sidecar resamples again anyway.
pub fn resample_mono(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || from_rate == 0 || samples.is_empty() {
        return samples.to_vec();
    }

    let ratio = to_rate as f64 / from_rate as f64;
    let out_len = ((samples.len() as f64) * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);

    for index in 0..out_len {
        let position = index as f64 / ratio;
        let left = position.floor() as usize;
        let fraction = (position - left as f64) as f32;

        let a = samples.get(left).copied().unwrap_or(0.0);
        let b = samples.get(left + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * fraction);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_output_puts_the_mic_on_the_left() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.push(Channel::Mic, &[1.0, 1.0]);
        mixer.push(Channel::System, &[-1.0, -1.0]);

        assert_eq!(mixer.take(2), vec![1.0, -1.0, 1.0, -1.0]);
    }

    #[test]
    fn a_starved_channel_becomes_silence_rather_than_shifting_the_other() {
        let mut mixer = Mixer::new(48_000, 2);
        // The system tap delivered nothing this tick — the output device is idle.
        mixer.push(Channel::Mic, &[0.5, 0.6, 0.7]);

        let frames = mixer.take(3);
        assert_eq!(frames, vec![0.5, 0.0, 0.6, 0.0, 0.7, 0.0]);

        // When the tap resumes, its samples land at the next frame — still aligned.
        mixer.push(Channel::System, &[-0.5]);
        mixer.push(Channel::Mic, &[0.8]);
        assert_eq!(mixer.take(1), vec![0.8, -0.5]);
    }

    #[test]
    fn asking_for_more_frames_than_exist_yields_silence_not_a_short_buffer() {
        let mut mixer = Mixer::new(48_000, 2);
        let frames = mixer.take(2);
        assert_eq!(frames.len(), 4, "the output must always be the length asked for");
        assert!(frames.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn listen_only_output_is_one_channel_of_system_audio() {
        let mut mixer = Mixer::new(48_000, 1);
        mixer.push(Channel::System, &[0.1, 0.2]);
        assert_eq!(mixer.take(2), vec![0.1, 0.2]);
    }

    /// The symptom this exists to stop: a conversation recording holds its first minute
    /// back for the scrub, so nothing is committable yet — and a meter fed from
    /// committed frames sits dead through all of it, indistinguishable from a dead tap.
    #[test]
    fn the_arrival_peak_moves_before_anything_is_committable() {
        let rate = 48_000;
        let held = rate as usize * SCRUB_WINDOW_SECONDS as usize;
        let mut mixer = Mixer::with_delay(rate, 2, held);

        mixer.push(Channel::Mic, &[0.4, -0.6]);
        mixer.push(Channel::System, &[0.2, -0.3]);

        assert_eq!(mixer.committable_frames(), 0, "the window still holds all of it");
        assert_eq!(mixer.take_arrival_peaks(), (0.6, 0.3));
    }

    /// Reset on read, or one loud moment would light the meter for the rest of the
    /// meeting and it would stop reporting anything at all.
    #[test]
    fn reading_the_arrival_peak_resets_it() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.push(Channel::System, &[0.9]);

        assert_eq!(mixer.take_arrival_peaks(), (0.0, 0.9));
        assert_eq!(mixer.take_arrival_peaks(), (0.0, 0.0), "nothing arrived since");
    }

    /// A muted microphone writes zeros to the file, so it reads as zero here too. The
    /// alternative is a meter that answers the user's voice while none of it is being
    /// kept — a mute button that looks like it did not work.
    #[test]
    fn a_muted_microphone_does_not_light_the_meter() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.set_muted(true);
        mixer.push(Channel::Mic, &[0.9, -0.9]);
        mixer.push(Channel::System, &[0.5]);

        assert_eq!(mixer.take_arrival_peaks(), (0.0, 0.5));
    }

    /// The scrub erases what was captured; the meter reports what is arriving. Blanking
    /// it would make ⌘⇧X look like it had stopped the recording.
    #[test]
    fn the_scrub_does_not_blank_the_meter() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.push(Channel::Mic, &[0.7]);
        mixer.scrub_mic();

        assert_eq!(mixer.take_arrival_peaks().0, 0.7);
    }

    /// The worst moment for the meter to go dark is the one right after somebody presses
    /// Conversation: the switch raises the commit delay from zero to the full scrub
    /// window, so the file stops growing for a minute — and the old meter, fed from
    /// committed frames, went dead at exactly the moment the user was watching to see
    /// whether their microphone had come up.
    ///
    /// Mirrors what `Recording::set_mode` does to the mixer: drain, widen, then hold.
    #[test]
    fn the_meter_stays_live_across_a_switch_to_conversation() {
        let rate = 48_000;
        let mut mixer = Mixer::new(rate, 1);
        mixer.push(Channel::System, &[0.3; 64]);

        assert_eq!(mixer.take_arrival_peaks().1, 0.3, "listen-only commits immediately");

        // The switch: nothing may be left buffered across the boundary, and from here
        // there is a microphone to protect.
        mixer.push(Channel::System, &[0.9; 32]);
        mixer.drain();
        mixer.set_channels(2);
        mixer.set_mic_present(true);
        mixer.set_delay_frames(rate as usize * SCRUB_WINDOW_SECONDS as usize);

        assert_eq!(
            mixer.take_arrival_peaks().1,
            0.9,
            "draining the queues must not take the meter with it"
        );

        mixer.push(Channel::Mic, &[0.5; 64]);
        mixer.push(Channel::System, &[0.2; 64]);

        assert_eq!(mixer.committable_frames(), 0, "the new delay holds all of it back");
        assert_eq!(
            mixer.take_arrival_peaks(),
            (0.5, 0.2),
            "both channels have to show up while the file is not growing"
        );
    }

    /// Muting must write zeros, not drop samples — dropping would shorten the left
    /// channel and desynchronise everything after the muted span.
    #[test]
    fn muting_writes_zeros_and_preserves_frame_count() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.set_muted(true);
        mixer.push(Channel::Mic, &[0.9, 0.9, 0.9]);
        mixer.push(Channel::System, &[0.1, 0.2, 0.3]);

        let frames = mixer.take(3);
        assert_eq!(frames, vec![0.0, 0.1, 0.0, 0.2, 0.0, 0.3]);
    }

    #[test]
    fn unmuting_resumes_recording_the_microphone() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.set_muted(true);
        mixer.push(Channel::Mic, &[0.9]);
        mixer.set_muted(false);
        mixer.push(Channel::Mic, &[0.4]);
        mixer.push(Channel::System, &[0.0, 0.0]);

        assert_eq!(mixer.take(2), vec![0.0, 0.0, 0.4, 0.0]);
    }

    #[test]
    fn the_system_channel_is_never_muted() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.set_muted(true);
        mixer.push(Channel::Mic, &[1.0]);
        mixer.push(Channel::System, &[0.75]);

        let frames = mixer.take(1);
        assert_eq!(frames, vec![0.0, 0.75]);
    }

    #[test]
    fn scrubbing_zeroes_pending_mic_audio_without_changing_its_length() {
        let mut mixer = Mixer::new(48_000, 2);
        mixer.push(Channel::Mic, &[0.9, 0.8, 0.7]);
        mixer.push(Channel::System, &[0.1, 0.2, 0.3]);

        let scrubbed = mixer.scrub_mic();
        assert_eq!(scrubbed, 3);

        let frames = mixer.take(3);
        assert_eq!(frames, vec![0.0, 0.1, 0.0, 0.2, 0.0, 0.3]);
    }

    #[test]
    fn a_runaway_channel_is_trimmed_rather_than_growing_without_bound() {
        let mut mixer = Mixer::new(1_000, 2); // 1 s cap = 1000 samples
        mixer.push(Channel::Mic, &vec![0.5; 1_500]);
        assert!(mixer.dropped_frames() > 0);
        assert!(mixer.buffered_frames() <= 1_000);
    }

    // ---- a microphone that stops delivering ----

    /// The failure this exists for. Waiting on both sides of every frame is what keeps
    /// the channels aligned, and it is also what lets a dead microphone stop the file.
    #[test]
    fn a_microphone_that_stops_delivering_freezes_the_system_channel_too() {
        let mut mixer = Mixer::with_delay(1_000, 2, 100);
        mixer.push(Channel::Mic, &vec![0.5; 200]);
        mixer.push(Channel::System, &vec![0.3; 400]);

        // 200 mic frames against 400 system frames: only the shorter side counts, so
        // 100 are committable and the other 200 frames of system audio are stuck.
        assert_eq!(mixer.committable_frames(), 100);

        assert_eq!(mixer.pad_mic_to_system(), 200);
        assert_eq!(
            mixer.committable_frames(),
            300,
            "padding must release the system audio the dead microphone was holding back"
        );
    }

    /// The mirror, and the one that actually cost a meeting. A process tap delivers no
    /// buffers at all while the app it follows is quiet, so an untouched system queue is
    /// the ordinary case rather than a fault — and it froze the file through every pause.
    #[test]
    fn a_quiet_tap_freezes_the_microphone_channel_too() {
        let mut mixer = Mixer::with_delay(1_000, 2, 100);
        mixer.push(Channel::Mic, &vec![0.5; 400]);
        mixer.push(Channel::System, &vec![0.3; 200]);

        assert_eq!(mixer.committable_frames(), 100);

        assert_eq!(mixer.pad_system_to_mic(), 200);
        assert_eq!(
            mixer.committable_frames(),
            300,
            "padding must release the microphone audio the quiet tap was holding back"
        );
    }

    /// What a tap that never speaks up does to a whole recording. Before the padding the
    /// file stopped at exactly the backlog cap and the rest of the meeting was evicted
    /// frame for frame, with nothing in the transcript to say it had happened.
    #[test]
    fn a_tap_that_never_delivers_does_not_cap_the_recording_at_the_backlog() {
        let delay = 100;
        let mut mixer = Mixer::with_delay(1_000, 2, delay);

        // Ten seconds of microphone at 1 kHz, a second at a time, with the tap silent
        // throughout — and the writer committing whatever it is allowed to, as it would.
        let mut committed = 0;
        for _ in 0..10 {
            mixer.push(Channel::Mic, &vec![0.5; 1_000]);
            mixer.pad_system_to_mic();
            let ready = mixer.committable_frames();
            mixer.take(ready);
            committed += ready;
        }

        assert_eq!(
            mixer.dropped_frames(),
            0,
            "no microphone audio may be evicted just because nothing was playing"
        );
        assert_eq!(
            committed,
            10_000 - delay,
            "the file must track the microphone, not stop at the backlog cap"
        );
    }

    /// Why this is a queue operation rather than a flag. Audio captured after the device
    /// recovers has to land after the gap, not inside it.
    #[test]
    fn padding_keeps_a_recovered_microphone_aligned() {
        let mut mixer = Mixer::new(1_000, 2);
        mixer.push(Channel::Mic, &[0.5]);
        mixer.push(Channel::System, &[0.1, 0.2, 0.3]);

        // Two frames went by with the device delivering nothing.
        assert_eq!(mixer.pad_mic_to_system(), 2);

        // It comes back on the fourth frame.
        mixer.push(Channel::Mic, &[0.8]);
        mixer.push(Channel::System, &[0.4]);

        let frames = mixer.take(4);
        assert_eq!(
            frames,
            vec![0.5, 0.1, 0.0, 0.2, 0.0, 0.3, 0.8, 0.4],
            "the recovered microphone must line up with the system audio captured beside it"
        );
    }

    /// Padding is not audio arriving. A meter that moved for it would say a dead
    /// microphone was live.
    #[test]
    fn padding_does_not_light_the_meter() {
        let mut mixer = Mixer::new(1_000, 2);
        mixer.push(Channel::System, &vec![0.6; 50]);
        let _ = mixer.take_arrival_peaks();

        assert_eq!(mixer.pad_mic_to_system(), 50);
        assert_eq!(mixer.take_arrival_peaks(), (0.0, 0.0));
    }

    /// A deliberate switch down already frees the system channel, and the mic queue still
    /// holds a minute of erasable audio the scrub can reach. Padding it would be wrong.
    #[test]
    fn a_deliberately_closed_microphone_is_not_padded() {
        let mut mixer = Mixer::with_delay(1_000, 2, 100);
        mixer.push(Channel::Mic, &vec![0.5; 200]);
        mixer.push(Channel::System, &vec![0.3; 400]);
        mixer.set_mic_present(false);

        assert_eq!(mixer.pad_mic_to_system(), 0);
        assert_eq!(
            mixer.committable_frames(),
            300,
            "a closed microphone is already out of the way"
        );
    }

    #[test]
    fn listen_only_has_no_microphone_channel_to_pad() {
        let mut mixer = Mixer::new(1_000, 1);
        mixer.push(Channel::System, &vec![0.3; 40]);
        assert_eq!(mixer.pad_mic_to_system(), 0);
    }

    /// Padding may not push the queue past the cap and start reporting dropped frames
    /// against audio that was never captured in the first place.
    #[test]
    fn padding_stays_inside_the_backlog_cap() {
        let mut mixer = Mixer::with_delay(1_000, 2, 100);
        mixer.push(Channel::System, &vec![0.3; 1_100]);
        let dropped_before = mixer.dropped_frames();

        mixer.pad_mic_to_system();
        assert_eq!(mixer.dropped_frames(), dropped_before);
    }

    // ---- the scrub window ----

    #[test]
    fn audio_inside_the_delay_is_not_committable_yet() {
        let mut mixer = Mixer::with_delay(1_000, 2, 500);
        mixer.push(Channel::Mic, &vec![0.5; 400]);
        mixer.push(Channel::System, &vec![0.5; 400]);
        assert_eq!(
            mixer.committable_frames(),
            0,
            "nothing should be committable while it is still inside the scrub window"
        );

        mixer.push(Channel::Mic, &vec![0.5; 200]);
        mixer.push(Channel::System, &vec![0.5; 200]);
        assert_eq!(mixer.committable_frames(), 100);
    }

    /// The whole point: audio spoken within the window can still be erased.
    #[test]
    fn scrubbing_erases_mic_audio_still_inside_the_window() {
        let mut mixer = Mixer::with_delay(1_000, 2, 500);
        mixer.push(Channel::Mic, &vec![0.9; 600]);
        mixer.push(Channel::System, &vec![0.3; 600]);

        assert_eq!(mixer.scrub_mic(), 600);

        // The 100 frames now old enough to commit carry silence on the left and the
        // untouched system audio on the right.
        let frames = mixer.take(100);
        assert!(frames.iter().step_by(2).all(|s| *s == 0.0), "mic audio survived the scrub");
        assert!(
            frames.iter().skip(1).step_by(2).all(|s| (*s - 0.3).abs() < 1e-6),
            "the scrub disturbed the system channel"
        );
    }

    /// The honest limit: audio already committed is beyond reach.
    #[test]
    fn scrubbing_cannot_reach_audio_already_taken_for_writing() {
        let mut mixer = Mixer::with_delay(1_000, 2, 500);
        mixer.push(Channel::Mic, &vec![0.9; 700]);
        mixer.push(Channel::System, &vec![0.3; 700]);

        let committed = mixer.take(200);
        assert!(committed.iter().step_by(2).any(|s| *s != 0.0));

        // Scrubbing afterwards only touches what is left.
        assert_eq!(mixer.scrub_mic(), 500);
    }

    #[test]
    fn a_mixer_with_no_delay_commits_immediately() {
        let mut mixer = Mixer::new(1_000, 1);
        mixer.push(Channel::System, &vec![0.5; 10]);
        assert_eq!(mixer.committable_frames(), 10);
    }

    #[test]
    fn pending_frames_covers_everything_still_held_for_the_final_flush() {
        let mut mixer = Mixer::with_delay(1_000, 2, 500);
        mixer.push(Channel::Mic, &vec![0.5; 300]);
        mixer.push(Channel::System, &vec![0.5; 300]);
        assert_eq!(mixer.committable_frames(), 0);
        assert_eq!(mixer.pending_frames(), 300, "the tail must still be flushable at stop");
    }

    // ---- switching mode mid-recording ----

    /// The switch drains both queues first, so the first stereo frame pairs audio
    /// captured at the same instant on both devices.
    #[test]
    fn widening_to_stereo_after_a_drain_keeps_the_channels_aligned() {
        let mut mixer = Mixer::new(1_000, 1);
        mixer.push(Channel::System, &[0.1, 0.2, 0.3]);

        let drained = mixer.drain();
        assert_eq!(drained, vec![0.1, 0.2, 0.3], "mono frames come out one per frame");
        assert_eq!(mixer.pending_frames(), 0, "nothing may straddle the switch");

        mixer.set_channels(2);
        mixer.set_mic_present(true);

        mixer.push(Channel::Mic, &[0.9]);
        mixer.push(Channel::System, &[0.4]);
        assert_eq!(mixer.take(1), vec![0.9, 0.4]);
    }

    #[test]
    fn raising_the_delay_raises_the_backlog_cap_with_it() {
        let mut mixer = Mixer::new(1_000, 1); // no delay: 1 s of slack, 1000 frames
        mixer.set_delay_frames(2_000);

        // Two seconds of audio inside a two-second window must survive: trimming it
        // would drop the very frames the scrub was just asked to protect.
        mixer.push(Channel::System, &vec![0.5; 2_000]);
        assert_eq!(mixer.dropped_frames(), 0);
        assert_eq!(mixer.committable_frames(), 0, "all of it is inside the window");
    }

    /// The failure this guards against: closing the microphone leaves its queue empty
    /// forever, and a `min` across both channels would then pin the file's length where
    /// it stood at the switch for the rest of the meeting.
    #[test]
    fn closing_the_microphone_does_not_stall_the_file() {
        let mut mixer = Mixer::new(1_000, 2);
        mixer.set_mic_present(false);

        mixer.push(Channel::System, &vec![0.5; 100]);
        assert_eq!(
            mixer.committable_frames(),
            100,
            "system audio must stay committable with no microphone feeding the other side"
        );

        let frames = mixer.take(2);
        assert_eq!(frames, vec![0.0, 0.5, 0.0, 0.5], "the left channel pads with zeros");
    }

    /// Microphone audio captured before the switch is still inside the scrub window and
    /// still aligned, so it belongs in the file rather than being discarded.
    #[test]
    fn microphone_audio_buffered_before_it_closed_is_still_written() {
        let mut mixer = Mixer::new(1_000, 2);
        mixer.push(Channel::Mic, &[0.7, 0.7]);
        mixer.push(Channel::System, &[0.1, 0.2, 0.3]);

        mixer.set_mic_present(false);

        let frames = mixer.take(3);
        assert_eq!(
            frames,
            vec![0.7, 0.1, 0.7, 0.2, 0.0, 0.3],
            "the two frames it did capture keep their place, then the channel goes quiet"
        );
    }

    /// The scrub has to keep working on audio captured while the microphone was open,
    /// which is why the delay is not dropped back to zero when it closes.
    #[test]
    fn the_scrub_still_reaches_microphone_audio_after_the_microphone_closed() {
        let mut mixer = Mixer::with_delay(1_000, 2, 500);
        mixer.push(Channel::Mic, &vec![0.9; 400]);
        mixer.push(Channel::System, &vec![0.3; 400]);

        mixer.set_mic_present(false);

        assert_eq!(mixer.scrub_mic(), 400, "held-back mic audio is still erasable");
    }

    #[test]
    fn resampling_is_a_no_op_at_a_matching_rate() {
        let samples = [0.1, 0.2, 0.3];
        assert_eq!(resample_mono(&samples, 48_000, 48_000), samples.to_vec());
    }

    #[test]
    fn resampling_scales_length_by_the_rate_ratio() {
        let samples = vec![0.5f32; 16_000];
        let out = resample_mono(&samples, 16_000, 48_000);
        assert_eq!(out.len(), 48_000);
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
    }
}
