# Hearsay

Local-first macOS app that records meetings, transcribes them on-device, and stores them as
searchable events. Single user, single machine, no server, no accounts.

---

## 1. Non-negotiables

These are not preferences. Violating any of them is a bug, even if the app still runs.

- **Nothing leaves the machine** except three named, opt-in exceptions, all using the
  user's own credentials:
  1. **LLM calls about one recording's transcript** (Anthropic or Gemini), made only
     when the user asks for a summary (§8a) or sends a question about that recording
     (§8b). One channel, two triggers, both requiring an explicit press. Never on a
     timer, never in the background, never for a recording the user is not looking at.
     **One exception, under exception 3's opt-in:** while Drive backup is connected and
     "Sort backups automatically" is on, each finished recording's transcript is sent
     once to choose its backup folder and name (§8f). Connecting Drive with the switch
     on is the press; turning the switch off stops it.
  2. **Google Calendar reads** (§11), when the user connects a calendar — read-only,
     titles and times only, and nothing is ever uploaded.
  3. **Google Drive backup** (§11a), when the user connects Drive — a finished
     recording's audio and transcript, to the user's own Drive, under the `drive.file`
     scope that lets Hearsay see only the files it created. **This is the only channel
     that carries audio**, and the only one that runs without a press per item:
     connecting is the opt-in, and disconnecting stops it.

  There is no fourth. Adding one is a spec change, not an implementation detail.

  The first two never carry audio. What they send is transcript text, which was produced
  on this machine.
- **No analytics, no telemetry, no crash reporting, no update checks.** Do not add a dependency that
  phones home. If a crate or npm package does background network I/O, it does not belong here.

  Hearsay *does* notice when it is older than the checkout, and says so. That is not an
  update check: the binary carries the commit it was built from and compares it against
  the local repository. No server is contacted and nothing is fetched. Any version of
  this that reaches the network is out.
- **One user.** No auth, no roles, no sharing, no multi-tenancy, no "workspace" concept.
- **The app works fully without an API key.** Recording, transcription, search, and playback must
  never be gated on the API. Missing key degrades to transcripts only — it never blocks.
- **`listen_only` never opens the microphone.** Not opened-and-muted. Not opened-and-discarded.
  Never opened. See §4.
- **No `unwrap()` outside tests.** `anyhow::Result` at boundaries, `thiserror` in the audio layer.

---

## 2. Stack

| Layer | Choice |
|---|---|
| Shell | Tauri v2 |
| Core | Rust |
| Frontend | React + TypeScript + Vite |
| Storage | SQLite via `rusqlite` (bundled feature) |
| Transcription | `faster-whisper` as a **Python sidecar** invoked from Rust |
| System audio | **Swift helper binary** using Core Audio process taps |
| Secrets | macOS Keychain via the `keyring` crate |
| Target | macOS 26.5.2, Apple Silicon |

Transcription is a Python sidecar, **not** Rust-native whisper bindings. That is a deliberate
choice; do not "simplify" it into `whisper-rs`.

### Layout

```
hearsay/
├── CLAUDE.md                 this file
├── Cargo.toml                workspace root
├── rust-toolchain.toml       pinned toolchain
├── crates/
│   ├── hearsay-audio/        AudioSource trait, WAV writer, ring buffer, mute, echo detection
│   └── hearsay-core/         db, transcription driver, compression, summaries, secrets,
│                             Google sign-in, calendar, Drive
├── src-tauri/                thin Tauri app: commands + state, no business logic
├── src/                      React frontend
├── helper/                   Swift audio helper (dumb pipe, see §3)
└── python/                   venv setup + faster-whisper sidecar
```

Everything the app writes at runtime lives in `~/Library/Application Support/hearsay/`.

**The asset protocol scope in `tauri.conf.json` must name that path literally**, as
`$HOME/Library/Application Support/hearsay/recordings/*`. It reads as though `$APPDATA`
belongs there, and it does not: Tauri expands `$APPDATA` to
`~/Library/Application Support/<identifier>`, so `$APPDATA/hearsay/recordings/*` points at
`.../com.hearsay.app/hearsay/recordings/*`, a directory nothing ever creates. Every
recording is then blocked from the webview, the `<audio>` element never loads, and the
Audio tab, click-to-seek, and the timestamps in an answer all silently do nothing — with
one `asset protocol not configured to allow the path` line in the log as the only sign.

---

## 3. System audio capture

Core Audio **process taps** (`AudioHardwareCreateProcessTap`). Available on macOS 14.4+; the target
is 26.5.2, so this is supported.

**Do not use** BlackHole, Loopback, Soundflower, or any virtual audio device. **Do not** ask the
user to change their sound output. **Do not** build a Multi-Output Device.

The user's audio routing stays untouched: volume keys keep working, AirPods connect and disconnect
freely, there is nothing to remember before a meeting. If some requirement appears to make that
impossible, **stop and say so** — do not fall back to a loopback device.

### The helper contract

`helper/` builds a Swift binary that:

1. Creates a `CATapDescription`.
2. Wraps it in an aggregate device.
3. Writes **raw interleaved float32 PCM to stdout**.
4. Writes the negotiated format (sample rate, channel count) to **stderr** as one line of JSON.

Rust spawns it and reads the pipe.

**Keep the helper dumb.** No buffering, no file writing, no policy, no reconnection logic, no
resampling. All of that lives in Rust, behind `trait AudioSource`.

**Prefer process-scoped taps over system-wide**, so a single meeting app can be captured while music
playing alongside stays out of the transcript.

### Failure mode to design against

The characteristic failure of an audio tap is **silence**: it runs, reports success, and captures
nothing. The helper must **never silently emit zeros**. If it cannot obtain a real tap — TCC
permission denied, no such process, aggregate device creation failed — it exits non-zero with a
diagnostic on stderr. A run that produces only zero samples is a failure to be reported, not a
quiet success.

On `SIGTERM` the helper stops the device, destroys the tap and aggregate device, flushes stdout,
and exits 0.

### Silence is judged over a window, never over the run

**"Has this tap ever produced a sample" is not a question worth asking.** A cumulative
count only grows, so one notification chime in the first seconds of a meeting leaves it
above zero for the rest of the recording and permanently disarms every check built on
it. A tap that dies twenty minutes in then runs to the end reporting success — which is
this section's failure mode wearing a disguise, and it has cost a real meeting.

So every silence check reads the count **over the last window**, and what is tracked is
how long the tap has been handing back nothing but zeros, reset the moment a real sample
arrives. This holds at all three layers that ask the question: the helper's own guard,
the Rust status the meter reads, and the banner.

- **A live alarm clears when audio returns.** A warning that cannot go away is one people
  learn to ignore, and this one has to still mean something the next time it appears. The
  longest outage is kept separately so the recording can still be judged afterwards.
- **"Stopped producing" and "never produced" are different faults**, reported
  differently. Sending someone to the permission settings for a tap that was working
  wastes the only time they have.
- **A device that has stopped delivering buffers at all is a stronger claim than
  silence**, and the only one worth interrupting somebody for. Silence can be an empty
  room; a source that has stopped is broken. Both are counted, because a banner driven by
  silence alone either cries wolf whenever the room goes quiet or says nothing when the
  device dies. Reporting a guess as a certainty trains people to ignore the certainty.
- **A finished recording is judged by how much of it is silence**, not by whether it
  holds a single non-zero sample. The second is satisfied by a stray chime.

`--probe` answers the same question before a meeting rather than after, and reports the
**share of the time** the tap was returning audio while something was provably playing —
not whether it ever did. A probe against silence reports that it proved nothing rather
than passing: the absence of evidence must never read as a pass.

---

## 4. Recording modes

Two modes. **`listen_only` is the default on every launch. Last-used mode is not persisted.**

### `listen_only` (default)

Opens the system audio tap **only**. The microphone is never opened — not opened-and-muted, never
instantiated at all.

This is relied upon: in this mode it must be *physically impossible* for room audio to reach disk.
The user attends info sessions where they never speak and may be talking to someone next to them.
Any code path that could construct a mic input in this mode is a defect.

### `conversation`

**A microphone that opens and delivers nothing is a failed start, not a quiet one.**
`cpal`'s `play()` returning `Ok` means the request was accepted; CoreAudio starts the IO
context afterwards, and when that fails the error is logged inside CoreAudio and never
surfaces. The stream then sits there delivering nothing and writes a whole meeting of
digital silence to the left channel. So the device has to prove itself by handing over a
buffer before the recording is allowed to proceed, and the recording is refused with an
explanation if it does not.

Buffers delivered are counted separately from non-zero samples, because a quiet room and
a dead device produce identical audio and only the first figure tells them apart.

Opens both and writes **one stereo WAV**:

- **left channel = mic**
- **right channel = system audio**

**Never mix to mono.** The channel split gives speaker attribution for free (left is the user, right
is everyone else) and guarantees sample alignment with no drift.

### Switching mode mid-recording

Both directions, on a deliberate press, from the same toggle. The info session that turns
into a conversation is a real thing that happens, and the alternative was stopping and
starting a second recording of the same meeting.

Nothing about §4's guarantee is weakened. **The microphone still only ever opens because
somebody pressed Conversation** — never on a timer, never on a calendar event, never
because a previous session was in that mode. A switch *down* closes the input device
outright rather than muting it, which is a stronger promise than §5 can make: mute keeps
the device open and writes zeros, this releases it.

**Going up costs a sub-second gap in the system channel, and there is no version of it
that does not.** §3's helper wraps its tap in an aggregate device, and while one exists,
opening an input device takes over four minutes against under 200 ms before it — which is
why `Recording::start` opens the microphone first. There is no way to add one later without
taking the aggregate device down. So the tap is stopped, the microphone opened, and the tap
started again.

- **The gap is padded into the file as true silence and written down as a span.** Unpadded,
  everything captured after the switch would land where the gap belongs and every later
  timestamp would sit early by its length.
- **The file is restrided, not replaced.** A WAV states its channel count before any audio
  exists, so `wav::promote_to_stereo` rewrites the frames already written with the
  recording moved to the right channel and the left silent. One file, one `audio_path`;
  export, seek, and re-transcription keep working. It goes to a temporary beside the
  original and is renamed over it, so an interruption leaves a playable recording. Refused
  past the 32-bit size fields — around six hours at 48 kHz — rather than truncated.
- **Nothing may be left buffered across the boundary.** The mixer is drained before it
  widens; a backlog on either side at that moment would offset the two channels for the
  rest of the recording and take the speaker attribution with it.
- **Neither device failing loses the recording.** No microphone: the tap goes back and the
  session stays in listen-only, which is what the user still believes it is. No tap: the
  session carries on with the microphone and says so, loudly, while the meeting is still
  happening.
- **The file decides how a recording is transcribed**, not the mode the session ended in. A
  recording that gained a microphone and then closed it again ends in listen-only with a
  stereo file, and reading that as one mono channel would take the silent left channel for
  the whole meeting. `events.mode` is corrected the moment the switch happens, and recovery
  takes it from the file — which cannot be wrong about its own shape.
- **The scrub keeps working after the microphone closes.** Up to a minute of microphone
  audio is still held back at that point, and that is exactly the audio someone closing
  their microphone is most likely to want gone. So it is gated on the file having a mic
  channel, and the commit delay deliberately stays where it is rather than dropping to zero
  and flushing all of it to disk.

Compressing the file instead of restriding it, or writing a second file alongside, were
both considered. A second file breaks `audio_path`, `wav::extract`, seek, and the one-pass
transcription model for the sake of avoiding a rewrite that takes seconds.

**A recording that switched carries its own markers** — `no_microphone` and
`system_audio_gap` in `capture_spans` (§8). A recording that stayed in one mode gets none:
`events.mode` already says which, and marking the whole of a listen-only transcript as
having no microphone tells the reader nothing they cannot see.

---

## 5. Mute

Only meaningful in `conversation` mode.

- The mute toggle **writes zeros into the left channel** while system audio keeps recording.
- **Do not stop or reopen the input device.** Zeros only. The device stays running.
- Global hotkey **⌘⇧M** via Tauri's global shortcut plugin. Must work while the app is unfocused.
- The menu bar item reflects mute state.
- Every mute span is persisted to `mute_spans` and rendered in the transcript as
  `[mic muted — MM:SS to MM:SS]`.

**Never silently omit a muted stretch of time.** A gap in the transcript with no marker is a bug.

---

## 6. Retroactive scrub

Mic audio passes through a **60-second ring buffer** before being committed to the WAV.
**⌘⇧X zeroes the buffer**, erasing a side conversation the user only realized was sensitive after
it started.

This is a primary feature, not a nicety. The mute button only helps someone who remembers to press
it beforehand; the scrub is what covers the case where they didn't.

Consequence: **both** channels are written to disk on a 60-second delay, not just the
mic. Committing the system channel immediately and the mic a minute later would leave the
two a minute out of step in the finished file, and every timestamp — along with the
speaker attribution resting on it — would be wrong. Listen-only has no microphone and so
nothing to scrub, and commits immediately.

So in `conversation` the file does not grow for the first minute of a recording, and that
is expected. **What must never be quiet during it is the level meter.** A meter fed from
committed frames reads zero for that whole minute, which is indistinguishable from §3's
characteristic failure — a tap that runs, reports success and captures silence. So the
meter reads the loudest sample *arriving* at the mixer, per channel, with an instant rise
and a fall fast enough that a tap which dies goes dark within a second. The two channels
are metered separately: a combined reading cannot say whether the microphone is among
what is being captured, so a mic that never came up looks like a quiet room until
playback.

---

## 7. Echo

On speakers, the other party's voice leaks through the air into the mic, appearing faintly on the
left channel and breaking speaker attribution. Handle it **two cheap ways only**:

1. **Detect and warn.** At record start and once a minute after, cross-correlate the two channels
   and look for a peak at **20–150 ms positive lag**. If found, show a non-blocking banner
   suggesting headphones.
2. **Dedupe at the text layer.** After transcribing both channels, drop any mic-channel segment
   closely matching a system-channel segment within 3 seconds. Normalized similarity,
   threshold ≈ **0.82**.

   "Within 3 seconds" is measured between the two segments' **spans**, not their start
   times: the recogniser starts a segment where the previous one ended, so a mic line
   after a pause is stretched back over it and can start seconds before the original it
   overlaps. And the mic line is compared against **runs of up to three adjacent system
   segments** as well as single ones, because the channels are segmented separately and
   one routinely splits a sentence the other heard whole. Both were missed by a test
   recording on speakers, leaving the other party's words attributed to the user.

**Do not implement** acoustic echo cancellation, adaptive filters, NLMS, or double-talk detection.

---

## 8. Data model

**Segments are the source of truth.** Summaries are derived and must be regenerable from stored
segments without re-transcribing. Store segments as **rows, not a blob**, so full-text search and
click-to-seek work.

```sql
events(id, title, ai_title, calendar_event_id, started_at, ended_at,
       mode, audio_path, summary_md, model_used, created_at, transcribed_at,
       audio_deleted_at)

segments(id, event_id, channel, start_ms, end_ms, text)   -- channel is 'mic' or 'system'

mute_spans(id, event_id, start_ms, end_ms)

capture_spans(id, event_id, kind, start_ms, end_ms)       -- kind is 'no_microphone' or
                                                          -- 'system_audio_gap'

chat_messages(id, event_id, role, content, created_at)    -- role is 'user' or 'assistant'
```

FTS5 over `segments.text`.

`transcribed_at` records that a pass *finished*, not that it found anything. Segment count
cannot stand in for it: a recording of a silent room has none either way, and treating
that as "never transcribed" would re-transcribe it on every launch forever.

`capture_spans` is its own table rather than a `kind` on `mute_spans`, for the reason
`audio_deleted_at` is not an inference from `audio_path IS NULL`. The zeros look
identical and the causes are not. A muted span is a microphone that was open and
deliberately silenced; `no_microphone` is one that was never open, so nothing said in the
room *could* have reached disk. Reading the second as the first has the transcript claim
the user chose to go quiet when in fact they were not being recorded — an assertion about
somebody's behaviour, made from a gap.

Written when the recording's channels were not what its mode says throughout — either
because the mode changed (§4), or because **a microphone stopped delivering while nobody
asked it to**: an interface unplugged mid-meeting, AirPods walking out of range. The
second leaves the mode alone, so `events.mode` still says `conversation` and the file is
still stereo, and without the span the silent left channel reads as the recorder sitting
quietly through their own meeting. A recording that stayed in one mode with both devices
behaving gets none.

### Interrupted recordings

`ended_at IS NULL` on a stored event means the app went away mid-recording — the machine
slept, the process was killed, the power went. The audio is still there, because the WAV
header is rewritten as the recording runs, so **a startup pass repairs and adopts these**:
`wav::repair` restores the header, `ended_at` is set from the length of the audio rather
than the clock, and anything with no finished transcription pass is queued for one.

That pass runs **synchronously in `setup`, before Tauri's event loop starts.** That
ordering is load-bearing: it is the only reason every unfinished event can safely be
treated as abandoned. On a background thread it could finalise a session the user had just
started.

### One transcription at a time

Each pass runs a `faster-whisper` process that takes every core it can get. Two of them
alongside a live recording starve the writer thread, and audio the mixer drops is gone
**with no marker in the transcript** — strictly worse than a transcript arriving later. So
passes queue, oldest first, and a queued recording says so in its detail pane.

Dropped audio is reported for the same reason a muted span is written down: it is a
stretch of missing speech with nothing in the file to show it was ever captured. A live
banner while it is happening, a warning at stop. Small amounts are normal — the mixer
trims clock drift between two devices — so the alarm is a threshold, not any drop at all.

### The transcript is readable before the pass finishes

`faster-whisper` hands segments back on a lazy iterator, so each one exists the moment it
is decoded rather than at the end of the pass. The sidecar emits every one on stderr as
it arrives, and the detail pane shows them — there is no reason the first minute of an
hour-long meeting should be unreadable while the last hour is still being decoded.

**This does not make transcription live.** Nothing runs during a recording; §1's
guarantee that audio reaches disk is worth more than a transcript arriving sooner, and a
`faster-whisper` process takes every core it can get. The mixer's backlog cap is one
second (`BACKLOG_SLACK_SECONDS`) and the writer loop wakes on a 100 ms sleep, so a
starved writer drops audio **with no marker in the transcript** — and the reader threads
starve first, blocking the helper in `write` where the loss happens inside Core Audio and
is not even counted. Passes run after the recording stops, one at a time, as before.

- **Streamed segments are not stored.** `replace_segments` at the end of a successful
  pass is still the only write. Storing previews would mean clearing the existing rows
  when a pass starts, and a pass that then failed would have destroyed a transcript that
  was fine — a re-transcription that fails must leave the previous one in place.
- **They are a preview of an unfinished result**, and the pane says so. The cross-channel
  echo pass (§7) runs only once both channels are done, so a mic line shown while the
  pass runs can still be dropped as an echo of the other party.
- **A preview carries the channel in the database's terms**, translated where the channel
  is known rather than left as the sidecar's `left`/`right`/`mono`. A line shown against
  the wrong speaker would swap sides the moment the stored transcript replaced it.
- **A malformed preview is a log line, not a failed pass.** The authoritative result is
  still coming on stdout.

---

## 8a. Summaries

The prompt lives in `crates/hearsay-core/src/summary.rs`, as a fixed frame with a
swappable middle. Its rules:

- **Bullets under headings, not paragraphs.** The `Overview` section picks two to four
  `##` headings named after what *this* conversation was about — not a fixed template. A
  recruiting session gets "The role" and "How to apply"; a coffee chat gets "About Dana"
  and "Advice she gave".
- **A `Worth remembering` section** for the details that are easy to lose: names, roles,
  deadlines, numbers, and the personal things worth recalling next time. Omitted when the
  transcript has none.
- **Action items are a separate schema field**, never a heading the model writes. Owner is
  an enum — `you` / `them` / `unassigned`. Never a guessed name.
- **Nothing invented.** Undecided stays undecided; garbled stays out. A `[mic muted]` span
  is passed to the model and explicitly not to be speculated about, and so are the two
  spans a mode switch leaves: `[no microphone]`, which the model is told not to read as
  the recorder staying quiet, and `[system audio not captured]`.

### What a summary contains is ticked before it is written

The Summary tab offers a checkbox per section and the user picks before pressing. They
never see prompt text: each section carries the paragraph that asks for it, in
`Section::instruction`, so a label and the wording it stands for cannot drift apart.

**The frame is not negotiable.** The preamble that establishes who the recorder and
`Them` are, and the accuracy block above, sit either side of the ticked sections, and no
combination of ticks can drop either. A test walks every combination to say so. A section
that quietly dropped the preamble would attribute every line to the wrong person; one
that dropped the marker rules would speculate about a muted span.

**Two sections are the app's opinion, and say so.** `What I struggled with` and `How I
did` assess the recorder rather than record what was said, which the rule above otherwise
forbids. They are allowed because the user asked a direct question about their own
recording, and they are marked as assessments wherever they are offered so a rating is
never mistaken later for something somebody said.

**An assessment may only judge what was recorded.** §8's rule that a gap must never become
an assertion about somebody's behaviour binds hardest here: marking someone down for a
stretch of `[no microphone]` would be rating them on silence that was never captured. The
accuracy block says outright that an unrecorded stretch is not evidence in either
direction.

**One summary, not a version per section.** Ticking three boxes is one request and one
`summary_md`, not three stored summaries — regenerating replaces what was there, as it
always has. Each press is one upload of that transcript on the user's key, which is the
reason "generate all of them" is not offered.

**The selection is remembered**, in `preferences`, and saved before the request goes out
so the tab returns to the same ticks when a provider is down. It is a preference about
how someone likes their summaries, not a safety control — §4's rule that the recording
mode is never persisted exists because a persisted mode could open a microphone nobody
asked for, and a checkbox cannot. **Unticking everything is refused, not defaulted**, at
both layers: substituting a summary the user did not ask for would hide the mistake.
Ticking nothing new leaves today's summary exactly as it was.

The recorder is addressed **by name**, set in Settings and stored in `preferences`
(a preference, not a secret — it is written into every prompt, so it does not belong in
the Keychain). Unset falls back to "You". The name is used in the transcript labels the
model reads and in rendered action items.

Structure is enforced by a JSON schema on both providers, so summaries are never parsed
out of prose.

**A body whose line breaks arrived escaped is repaired.** A model asked for JSON against
a schema sometimes writes the escape itself, emitting the two characters `\` and `n`
inside the string value; they decode as those two characters rather than as a line break,
and the summary renders as one unbroken paragraph — every heading, bullet and blank line
is a line-start construct, so all of them are lost at once. Repaired only when the body
holds no real line break, which is the signature of a whole body escaped in one go: a
`\n` inside otherwise well-formed markdown is likelier to be something that was said,
and this is a decoding fix rather than a judgement about content. Rows written before the
repair existed are fixed by migration rather than regenerated — the text is all there, so
it needs no API call, no key, and no second upload of the transcript, and a regenerated
summary would not be the same one.

**A body whose words arrived in fragments is refused, not stored.** A summary is
occasionally returned token-shredded — "the revenue cycle team" arriving as "the re
venu e cycl e team", spaces landing on the boundaries the text was tokenised at. It is
neither a refusal nor a truncation: the response is well-formed JSON matching the
schema, so every check that reads `stop_reason` passes, and the body stores and renders
looking authoritative. Unlike an escaped newline it **cannot be repaired**, because
closing the gaps means deciding which of them were in the text to begin with and
`in-ho use` cannot be told from a real hyphenation without guessing. So it is reported
and the user presses again, which is the only thing that fixes it — and deliberately not
retried automatically, for the reason a timeout is not: a second attempt is a second
upload of the transcript and a second charge on the user's key, and §1's channel opens on
an explicit press. Recognised by the share of one-letter words, which shredding leaves
behind in bulk and prose does not, since only "a" and "I" stand alone; measured over the
title, the body and the action items at once, because shredding hits all three and each
is far too short to judge alone. A floor on the count and a minimum length sit under the
share, so an initial or a "plan B" cannot convict a short summary.

### The model is a list, not a name

Naming one Gemini model fails in both available directions, so Hearsay tries several in
order and uses the first that answers.

- **A pinned version rots.** `gemini-2.5-flash` was pinned and stopped being offered to
  new keys within weeks.
- **An alias rides whatever Google shipped last week.** `gemini-flash-latest` was the fix
  for that, and it is hot-swapped to the newest Flash release — *including a preview or
  experimental one*. A newly released model is capacity-starved for its first weeks and
  the API sheds that load as 503 "this model is currently experiencing high demand". That
  is server-side and Google-wide: not the key, not the request, and not something a paid
  tier or a longer backoff fixes.

So a mature stable release is tried first — summarising is not a frontier task, which is
the same reason §8a picks Flash over Pro — and **the alias stays last**, as the backstop
that cannot rot. **A Flash-Lite release sits just ahead of the alias**: Gemini's free tier
counts requests per model per day, and a Lite model has an allowance of its own that is
still there when the Flash models are all busy or spent — a slightly plainer summary
beats none. A 503 that survives all three attempts, a spent daily quota, or a 404 for a
name that has been retired, moves to the next candidate; **any other rejection stops the
walk**, because a bad key or an over-long transcript would be rejected identically by
every model and trying them all would upload the transcript once per model to learn the
same thing.

**`events.model_used` records the model that answered, not the one asked first** — they
differ whenever the first choice was out of capacity, and a summary whose provenance is a
guess cannot be compared against another later.

When nothing answers, **the failure names every model tried.** Told only about the last,
an out-of-capacity provider reads as one broken model, and the user goes looking for a
setting to change instead of waiting.

### Thinking is asked to stay low

Gemini 3.x Flash defaults to *medium* thinking, and on a transcript of any length that is
the difference between a summary arriving in seconds and one arriving in minutes — with
the thought tokens charged to the user's key either way. So `thinkingLevel` is set to
**low**, for the reason §8a already picks Flash over Pro: this is summarising, not
reasoning. The model reorganises text it has been handed, under a schema that already
fixes the shape of the answer, and is told not to infer anything the transcript does not
say. Not `minimal`, because the action items do need it to work out who committed to what.

**The field is nested inside `thinkingConfig`, not set beside `maxOutputTokens`.** Put
flat in `generationConfig` it is rejected as an unknown name — and because that reads as
the hint being refused, the request is quietly sent again without it, the model runs at its
default medium, and nothing on screen says the hint was dropped. A silent return to the
behaviour the hint existed to prevent.

`thinkingLevel` arrived with Gemini 3.x; before it the same intent was `thinkingBudget`, a
token ceiling. The API rejects the wrong one with a 400 naming the field and refuses both
at once, so **the dialects are tried in turn, newest first**, rather than the intent being
abandoned at the first refusal. Only a model that takes neither is sent a request with no
hint — still worth sending, just slower. Matched on the field name, so a genuine
`INVALID_ARGUMENT` is still reported, and deliberately not folded into the busy-provider
retry: that exists for a provider which never looked at the request, and this is one that
looked and objected to a single field.

### What a summary pass can honestly report

**Elapsed time, not a percentage.** Transcription has a real progress bar because it
decodes a known number of seconds of audio and can say how far it has got. A summary is
one request: it is sent, and then an answer comes back or it does not. There is no
intermediate signal to draw a bar from, and drawing one anyway would be inventing a
position — the same class of lie as a seek button that does nothing when pressed. So what
is shown is what is true: that it is still running, for how long, and, past 45 seconds,
that there is nothing further to report from a single request. A wait being sat out is
named as one (§8a).

**The pass outlives the tab.** The state and the listener live in the detail pane, beside
transcription's, and the strip renders above the tab body — a summary started and then
looked away from used to finish into nothing, because the listener was torn down with the
tab and no refresh ever ran. A pass is cleared when the selected recording changes, so
one recording's elapsed time is never shown against another's summary.

**A pass that outran the window is notified**, using the same desktop notification the
silent-recording warning uses, and only past 20 seconds — below that the window was
almost certainly still being watched, and announcing something the user just saw happen
is noise. A missing notification permission is survivable and silent: the pane says the
same thing on screen.

### A busy provider is a wait, not a rejection

Both providers shed load, and they say so with a status: 503 from Gemini, 529 from
Anthropic, 429 for a rate limit, 500/502/504 for their own faults. None of those is a
verdict on the request, so **the request is sent up to three times with a doubling wait**
before the failure is reported. Reported as a rejection instead, a one-second capacity
blip reads as a bad key, a retired model, or something wrong with the recording.

- **Only a busy response is retried.** Everything else is the provider's verdict on what
  was sent, and a bad key or a retired model will be rejected identically however many
  times it is sent.
- **The provider's own figure decides the wait, where it gives one** — Anthropic in a
  `retry-after` header, Gemini in a `RetryInfo` inside the error body. It is the only
  party that knows how long its spike will last. Ignored, three attempts spanned six
  seconds and reported an outage the provider had said to come back to in twenty. Capped
  at 30 seconds, because a wait long enough to be indistinguishable from a hang is worse
  than being told to try again; the doubling wait, starting at five seconds, applies when
  the provider says nothing. A `retry-after` given as an HTTP date is not read: it is on
  the provider's clock, and a skewed one would turn a short wait into a long one.
- **The wait is shown, not just logged.** A retry is invisible from the outside — the
  button spins and nothing says why — and waiting out the provider's own delay makes that
  silence long enough to read as a hang, which is the same class of failure as a control
  that looks live and does nothing. So each wait emits a `waiting` stage carrying the
  attempt, the total, and the seconds, and both panes say the provider is busy and when
  the next attempt goes out. The summary pane adds that nothing has been lost; the Ask
  pane does not need to, because the question is still in front of the person.
- **A spent daily quota is not a busy provider**, although both arrive as 429. Gemini's
  free tier gives each model its own count of requests per day, and once it is used up
  the answer is a `QuotaFailure` whose `quotaId` names a `PerDay` window and a
  `RetryInfo` measured in hours. Read as busy, it was waited on three times and then
  reported as "too busy, try again in a minute" on a model that could not answer until
  the next day. So it is not retried: the walk moves straight to the next model, which
  has a count of its own, and a walk that fails says which models had no quota left and
  when the provider says it resets. Read from `quotaId`, not the message prose. A
  per-minute quota is still an ordinary busy wait.
- **A timeout or a failed connection is deliberately not retried**, even though it might
  well succeed. The provider may have received and processed that request, so sending it
  again is a second upload of the transcript and a second charge on the user's key for an
  answer that may already exist. A busy response is the provider's own word that it never
  got that far.
- **This is not a new outbound channel.** §1 allows exactly two, and this adds neither: it
  is the same explicit press, sent again after the provider declined to handle it. Never
  on a timer, never in the background.

---

## 8b. Asking about a recording

The **Ask** tab answers questions about one recording. It exists for a specific reason:
without it, finding one detail in an hour of transcript means pasting the whole transcript
into somebody else's chat window — which sends the same text to a service the user did not
choose, under an account they may not control. This sends it to the provider and key
already configured, and only when a question is sent.

The prompt lives in `crates/hearsay-core/src/chat.rs` as one editable string, like the
summary prompt. Its rules:

- **Answers come from the transcript and nothing else.** When it does not contain the
  answer, say so and stop — no reasoning towards a likely answer, no general knowledge
  offered instead. The user is asking what was said, not what is usually true.
- **Timestamps are cited as `[MM:SS]`** and rendered as buttons that seek the audio, so an
  answer can be checked rather than trusted.
- **A `[mic muted]` span is never speculated about.** If the answer might lie inside one,
  the answer is that it might lie inside one. The same holds for the two spans a mode
  switch leaves (§4): inside a `[no microphone]` stretch the recorder may have been
  speaking and none of it was kept.
- **Garbled transcription is reported, not silently corrected.**

Free text, not a schema: an answer is prose, and there is no structure to enforce.

Conversations are stored in `chat_messages` and deleted with the event. A question whose
answer never arrives is **withdrawn** rather than left in place — kept, it would be
replayed as history on every later question, sending the model a turn it never answered.

The busy-provider retry in §8a applies here too, and matters more: a withdrawn question
costs the user what they typed, so a capacity blip must not be what causes one. The
question is still handed back to refill the box when a failure is real.

---

## 8c. Saving the audio

The Audio tab has **Save a copy**, which writes the recording to a path the user chose in
a save sheet. Local only — this is a file copy, not a share, and no network is involved.

- The extension decides the format: **`.m4a`** (AAC at 96 kbps, roughly 43 MB an hour,
  the default the sheet prefills) or **`.wav`** (the original bytes, copied verbatim).
- **A recording already compressed (§8e) is copied, not re-encoded**, when it is saved
  whole as `.m4a` — it is already AAC at this bitrate, and a second encode only loses.
  A `.wav` copy or a span of one is made from a decode of the `.m4a` into Hearsay's own
  directory, so the cut is still on an exact frame boundary.
- **A span can be saved instead of the whole recording** — the reason to keep audio is
  usually one part of it. `wav::extract` cuts on a frame boundary and copies the sample
  bytes across without decoding them, so a span of a `conversation` recording keeps its
  two channels aligned. For an `.m4a` the cut happens first and the compression second,
  because `afconvert` converts whole files and cannot trim; the intermediate WAV goes in
  Hearsay's own directory, never `/tmp`, and is removed even when the export fails.
- **A span is named in the file**, as `<title> <date> 3m12s to 8m45s.m4a`. A clip that
  does not say which part of the meeting it is cannot be placed again later. No colons:
  the Finder renders one as a slash.
- **A selection that holds no audio is reported, not written.** Empty and reversed spans
  are refused rather than clamped, and a start past the end of the recording is an error —
  an exported file that opens and plays nothing is the same silent failure as a dead tap.
- The AAC pass is `/usr/bin/afconvert`, which ships with macOS. **Do not bundle an
  encoder** and do not depend on a Homebrew `ffmpeg` or `lame` being present.
- **`.mp3` is refused with an explanation**, not silently satisfied. macOS decodes MP3 and
  cannot encode it, and writing AAC under an `.mp3` extension would be a file that lies
  about itself.
- **The channel split survives the copy.** §4's "never mix to mono" holds here too: a
  `conversation` export stays stereo, so the exported file keeps its speaker attribution.
- A recording that is still running cannot be exported — its header understates its length
  until the next sync, so the copy would be short by an unpredictable amount with nothing
  to mark what was missing.
- Hearsay never picks the destination itself. There is no "Exports" folder, no default
  drop into `~/Downloads`; the audio leaves the app only where the user pointed it.

---

## 8d. Deleting the audio, keeping the transcript

Audio is the only thing Hearsay writes that grows without bound: 16-bit PCM at the rate
the devices negotiated, which is about **700 MB an hour in `conversation` and half that
in `listen_only`** — a recording switched mid-session (§4) is restrided, so it weighs the
`conversation` rate for its whole length, not just from the switch. Everything else is text and rounds to nothing beside it. The Audio tab
has **Delete the audio**, which removes the file and keeps everything written from it.

This works because §8 already holds: **segments are the source of truth**. The transcript,
the summary, the FTS index and the stored questions are all rows, none of them read from
the file, so all of them survive it. **Ask keeps working** — it reads `segments`, never the
WAV.

- **Always a deliberate, per-recording press.** No timer, no age policy, no background
  sweep, no "delete audio older than 30 days". Hearsay does not destroy a user's data on a
  schedule, and this is the one feature where it would be most tempting.
- **`audio_deleted_at` is its own column**, not an inference from `audio_path IS NULL`.
  Absence cannot say why. A recording whose file never arrived and one whose audio was
  thrown away on purpose must not look identical, because the consequences of the second
  have to read as a decision rather than as a fault. Same reasoning as `transcribed_at`.
- **`audio_path` is cleared in the same statement.** A dangling path would have the webview
  build an `<audio>` source that never loads, and `untranscribed_events` — which keys on
  `audio_path IS NOT NULL` — would offer the recording for transcription on every launch
  forever, against a file that is deliberately gone.
- **Three refusals, all because the audio cannot be rebuilt from anything else.** A live
  recording's file is still being written; a recording with a transcription pass in flight
  is being read right now and would fail partway; and **a recording that has never been
  transcribed is refused outright**, because deleting its audio leaves an empty row rather
  than a saving. Passes in flight are tracked by id — the ticket queue orders them but does
  not say whose they are.
- **The file goes before the row is marked.** Marking first and then failing to remove it
  would orphan the audio: still on disk, still taking the space, with nothing left pointing
  at it to try again.
- **Seek stops being offered, rather than silently doing nothing.** Transcript lines and
  the `[MM:SS]` citations in an answer become plain text — not disabled buttons, which dim
  their text and cannot be selected, and this is a transcript. A control that looks live
  and does nothing when pressed is the same class of failure as a dead tap.
- **Re-transcribing is gone for good**, and both it and Save a copy say *deleted* rather
  than *missing*. The transcript on disk is now the only one this recording will ever have.
- **The list shows what each recording weighs**, because choosing what to delete is a
  comparison and nobody makes one by opening every recording in turn.

Since §8e a finished recording is already compressed, so what this reclaims is the
`.m4a` — roughly 43 MB an hour rather than 700.

---

## 8e. Compressing a finished recording

A recording is **captured as a WAV and kept as an `.m4a`**. The WAV is not negotiable while
the recording runs: its header is rewritten as it goes, so a recording cut short by sleep,
a crash or a dead battery is still readable and the startup pass (§8) adopts it. An MP4
writes its index last, and one cut short is unreadable — compressing during capture would
trade a few hundred megabytes for the whole meeting whenever the process dies.

Once the transcript is stored, the WAV has done that job. **A finished transcription pass
replaces it with an AAC copy** — the same `afconvert` pass and 96 kbps as an `.m4a` export
(§8c), roughly 43 MB an hour against 700 — before reporting itself done.

- **The copy is checked before anything is removed.** Written under a working name, then
  compared with the original by `afinfo`: the same channel count, and a length within half
  a second (AAC rounds to 1024-sample frames and carries a priming delay, so the two are
  never identical to the sample). Only a copy that passes is given the final name. A
  converter that exits cleanly having written a short or mono file is exactly the silent
  failure this project treats as a bug, and here it would cost the audio for good.
- **The row moves before the WAV goes.** Interrupted the other way round, a recording
  would point at a file that is gone; this way round, it leaves a spare WAV.
- **A recording that cannot be compressed keeps its WAV.** It is logged, not reported as a
  failed pass: the transcript was stored and nothing was lost.
- **The channel split survives** (§4). A `conversation` recording stays stereo with the
  microphone on the left; a `listen_only` one stays mono.
- **Readers that need PCM decode on demand.** The transcription sidecar reads through
  `soundfile`/libsndfile, which cannot decode AAC, and a span export cuts on WAV frame
  boundaries. Both ask `compress::readable_wav` for a scratch WAV decoded from the `.m4a`,
  in Hearsay's own directory and removed however the call ends. Re-transcribing a
  compressed recording therefore still works, a few seconds slower.
- **Compression takes the transcription queue and the in-flight mark.** It removes the
  file a pass, a deletion or a re-transcription would otherwise be reading, so it waits its
  turn behind them and refuses them while it runs. A pass reads the recording's path from
  the row when its turn comes, not when it was queued, since a compression ahead of it may
  have moved the file.
- **On launch, transcribed recordings still held as a WAV are queued for compression** —
  those transcribed before this existed, and any whose pass stored its transcript but
  died before compressing. This is a format change, not a deletion: §8d's rule against
  sweeping on a schedule is about destroying a user's audio, and this keeps all of it.

## 8f. Backing up to Google Drive

Once Drive is connected (§11a), every recording **started after the moment it was first
connected** is sent to `Hearsay Backups/<folder>/` in the user's Drive, as two files with
one name: `<date> - <title> (#id).md` (title, date, summary, full transcript) and
`… .m4a`. Recordings from before that moment are never sent — they predate the user's
request, and may already have been copied by hand. Reconnecting does not move the moment.

- **"Backed up" means Drive confirmed it.** Each upload is compared with Drive's own
  `sha256Checksum` of the bytes it kept (the size when Drive gives no checksum, and
  nothing on trust when it gives neither). `backed_up_at` is written only after every file
  passed. The "Free up space" screen deletes audio on the strength of this line, so it is
  never drawn because a request returned 200.
- **The backup waits for compression** (§8e). A recording still held as a WAV is not
  ready: sending it would upload sixteen times the bytes for a file about to be replaced.
- **Progress is saved per file.** A pass that uploaded the transcript and died before the
  audio resumes at the audio, rather than leaving a second copy of the transcript in Drive.
- **The folder is decided once, before anything is uploaded**, so files land where they
  belong instead of being moved after. With sorting on and an API key set, `classify`
  asks the summary provider for one folder from a fixed list and a specific title — the
  only LLM call made without a press (§1). Off, with no key, or on any failure, the
  backup goes to `Unsorted` under the recording's own title: a backup must never wait on a
  provider being up. An answer naming a folder off the list is treated as Unsorted, so a
  model can never create a folder in someone's Drive.
- **One thread does it**, for the life of the app, so two passes never send the same
  recording. It is nudged when a pass finishes, when a compression finishes and when Drive
  is connected, and otherwise wakes every ten minutes — which is how a backup that failed
  offline is retried without the user doing anything. A pass stops at the first error
  that means Google cannot be reached at all.
- **Folder ids are cached and checked.** The user can delete or move a folder in Drive at
  any time; a cached id is used only if Drive still has it, untrashed, in the right
  parent. Otherwise it is found or made again.
- **The detail pane says where it went**: "✓ Transcript and audio backed up to Hearsay
  Backups/<folder>", linking to the folder, or the last error with a way to retry.
- **A summary written later does not update the backup.** The `.md` is the transcript as
  it stood when it was sent.

### Free up space

Settings → Backup lists recordings whose audio is **backed up and still on this Mac**,
largest first, and deletes the audio of exactly the ones the user ticks — §8d's deletion,
for several at once. Nothing is ticked to begin with, and nothing here ever runs by
itself.

- **Listing is not deleting.** The list reads only the database and the disk. At the
  moment of deletion each recording is checked against Drive again: the audio file must
  still exist there, not be in the bin, and have the SHA-256 of the file on disk. One that
  fails is kept, and shown with the reason.
- **§8d's refusals all still apply**, through the same function: not while recording, not
  while a pass is reading it, not before it is transcribed.
- **Audio that was never backed up is never offered.** There is no path from this screen
  to a file that exists only on this machine.

---

## 9. Secrets

Summary API keys live in the **macOS Keychain** via the `keyring` crate. Either
**Anthropic** or **Google Gemini** — the user picks, since it is their key and their
account the text is sent to. Only the summary call differs between them; everything else
in the app is identical either way, and both remain optional.

Never a `.env`. Never in SQLite. Never in a log line. Never in an error message.

---

## 10. Design

### Palette — use these exact values, introduce no others

| Token | Hex | Use |
|---|---|---|
| royal | `#112250` | sidebar, headings, primary text |
| sapphire | `#3C507D` | secondary text, active nav, selected borders |
| quicksand | `#E0C58F` | accent — **recording state only** |
| swan | `#F5F0E9` | list canvas, inline panels |
| shellstone | `#D9CBC2` | hairlines |
| white | `#FFFFFF` | cards, detail pane |
| danger | `#9B4A3F` | destructive confirmations only |

### Quicksand is a safety signal

Quicksand means **recording**. Start button, live indicator, mode badge. **Nothing else in the app
is ever gold** — not save buttons, not links, not highlights, not hover states.

A glance must answer "is audio being captured right now?" If gold appears anywhere else, that
glance becomes a guess.

### Layout

A control bar across the top, then two panes. No nesting, no back button.

1. **Top bar** (royal) — record button, mode toggle, source picker, nav icons. Doubles as
   the window's drag region, since the title bar is transparent.
2. **Event list** (swan canvas) — grouped by day, cards on white
3. **Detail** (white) — title, date, peer tabs *Summary / Transcript / Audio*

The controls were a left column originally. Four short controls in a full-height strip
left most of it empty, and took width away from the two panes that hold the content.

### Typography

Two macOS system faces, so nothing is ever fetched from a font CDN — a webfont would have
a privacy-first recorder phoning home to render its own chrome.

| Role | Face |
|---|---|
| Display — titles, headings, wordmark, empty states | **New York** (`ui-serif`) |
| Interface — everything else | **Avenir Next** |
| Timestamps, durations, hotkey hints | **SF Mono**, tabular numerals |

Anything that *names a thing* is set in the serif; the interface around it is the sans.
Section labels are small letterspaced caps, so the panes read as an index.

Sentence case everywhere. **Two weights only: 400 and 500** — the serif carries emphasis
through shape and size, never through a heavier cut. Light mode first.

Spacing comes from one scale (`--s1`…`--s7`, 3–30px) and is deliberately tight: this is a
working tool showing a lot of text at once, where airiness reads as emptiness.

---

## 11. Calendar

Optional and off until connected. Google OAuth via an **installed-application loopback**:
a local HTTP server on a random port receives the redirect, so no credential passes
through a URL bar. PKCE (S256) throughout.

The user supplies their own OAuth client — Hearsay embeds none, because an embedded
client would route every user's calendar access through credentials they do not control.
Client details and tokens live in the **Keychain**, never in SQLite or a file.

- Scope is `calendar.readonly`. Hearsay cannot create, change, or delete anything.
- Only event titles and times are read. Attendees, descriptions, and attachments are not
  requested and not stored.
- A recording is matched to an event by **greatest time overlap**, requiring at least a
  quarter of the recording's duration — so joining late still matches, and clipping the
  end of the previous meeting does not.
- A calendar title replaces the default `Recording, <time>` name only. A title the user
  typed is never overwritten.
- When a meeting starts, the menu bar **offers** to record. It never starts on its own.
  Offered once per meeting, never repeated.

The sign-in itself lives in `google.rs`, shared with Drive (§11a). Each connection is a
grant of its own, with its own scope and its own tokens.

**Summaries are never written back to the calendar.** This was considered and rejected: a
calendar event's description is visible to every guest on the invite, and Google offers
no per-person private field. Writing a summary there would push notes about a 1:1, an
interview, or a vendor call to everyone present, irreversibly. The detail pane has a
**Copy summary** button instead, which leaves the judgement of who should read it with
the person who was in the room. Adding write access would also mean upgrading the OAuth
scope beyond `calendar.readonly`, which §1 rules out.

---

## 11a. Google Drive

Optional and off until connected, for backing recordings up to the user's own Drive.
The same loopback sign-in as §11 (`google.rs`), as **a separate grant**: its own scope,
its own tokens in the Keychain, so disconnecting Drive never touches the calendar and the
other way round.

- **Scope is `drive.file`.** Hearsay can see and change only files it created itself — it
  cannot list, read or touch anything else in the user's Drive. It is also a non-sensitive
  scope, so a published consent screen needs no Google verification and the 7-day
  expiry of a Testing-mode grant (§11's setup) does not apply.
- **The calendar's OAuth client is reused when there is one.** A client only identifies
  the user's Google Cloud project and grants nothing by itself; reusing it makes
  connecting one press. The secret never reaches the frontend: the command takes empty
  fields to mean "the client on file".
- **The account is shown.** With several Google accounts signed in to a browser, picking
  the wrong one in Google's chooser is easy and silent, and every backup would then land
  somewhere the user is not looking. The account is asked for once at connect — which
  also proves the Drive API is enabled, the commonest setup mistake — and stored with the
  tokens, so Settings reads it without touching the network.

---

## 12. Ground rules

- **Every commit builds.** If one doesn't, fix it before moving on.
- **The app runs and is usable from commit 16 onward.** No stubbed screens. No `TODO` in a code path
  the user will hit.
- `.gitignore` covers the venv, model weights, recordings, and the SQLite file. None of those are
  ever committed.
- If a macOS permission prompt appears, **stop and say exactly what to click.** Do not work around
  it, do not script around it.
- If something in the spec is wrong or won't work, **say so and stop** rather than silently
  substituting a different approach.
